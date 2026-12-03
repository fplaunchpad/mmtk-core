use atomic::Ordering;

use crate::global_state::GlobalState;
use crate::plan::Plan;
use crate::policy::space::Space;
use crate::scheduler::GCWorkScheduler;
use crate::util::constants::BYTES_IN_PAGE;
use crate::util::conversions;
use crate::util::options::{GCTriggerSelector, Options, DEFAULT_MAX_NURSERY, DEFAULT_MIN_NURSERY};
use crate::vm::Collection;
use crate::vm::ObjectModel;
use crate::vm::VMBinding;
use crate::MMTK;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;

/// GCTrigger is responsible for triggering GCs based on the given policy.
/// All the decisions about heap limit and GC triggering should be resolved here.
/// Depending on the actual policy, we may either forward the calls either to the plan
/// or to the binding/runtime.
pub struct GCTrigger<VM: VMBinding> {
    /// The current plan. This is uninitialized when we create it, and later initialized
    /// once we have a fixed address for the plan.
    plan: MaybeUninit<&'static dyn Plan<VM = VM>>,
    /// The triggering policy.
    pub policy: Box<dyn GCTriggerPolicy<VM>>,
    /// Set by mutators to trigger GC.  It is atomic so that mutators can check if GC has already
    /// been requested efficiently in `poll` without acquiring any mutex.
    request_flag: AtomicBool,
    /// Multiplier applied to a `Bounded` nursery's min/max budget (default 1). Bindings whose
    /// VM has per-thread/per-domain minor heaps can set this to the live domain/thread count
    /// (`set_nursery_scale`) so the shared-nursery budget scales like N domain-local nurseries.
    /// The nursery "size" is only an accounting budget consulted at trigger checks — updating
    /// this does no eager work (no mapping, no copying); the new budget simply takes effect at
    /// the next trigger evaluation / collection.
    nursery_scale: AtomicUsize,
    /// Survival-driven multiplier on a `Bounded` nursery's max budget
    /// (default 1; the plan doubles or halves it, see MMTK_NURSERY_ADAPT).
    nursery_boost: AtomicUsize,
    scheduler: Arc<GCWorkScheduler<VM>>,
    options: Arc<Options>,
    state: Arc<GlobalState>,
}

impl<VM: VMBinding> GCTrigger<VM> {
    pub fn new(
        options: Arc<Options>,
        scheduler: Arc<GCWorkScheduler<VM>>,
        state: Arc<GlobalState>,
    ) -> Self {
        GCTrigger {
            plan: MaybeUninit::uninit(),
            policy: match *options.gc_trigger {
                GCTriggerSelector::FixedHeapSize(size) => Box::new(FixedHeapSizeTrigger {
                    total_pages: conversions::bytes_to_pages_up(size),
                }),
                GCTriggerSelector::DynamicHeapSize(min, max) => 'dynamic_heap_size: {
                    let min_pages = conversions::bytes_to_pages_up(min);
                    let max_pages = conversions::bytes_to_pages_up(max);

                    if *options.plan == crate::util::options::PlanSelector::NoGC {
                        warn!("Cannot use dynamic heap size with NoGC.  Using fixed heap size trigger instead.");
                        break 'dynamic_heap_size Box::new(FixedHeapSizeTrigger {
                            total_pages: max_pages,
                        });
                    }

                    Box::new(MemBalancerTrigger::new(min_pages, max_pages))
                }
                GCTriggerSelector::SpaceOverheadSize(min, max, overhead_pct) => 'space_overhead: {
                    let min_pages = conversions::bytes_to_pages_up(min);
                    let max_pages = conversions::bytes_to_pages_up(max);
                    if *options.plan == crate::util::options::PlanSelector::NoGC {
                        warn!("Cannot use space-overhead heap size with NoGC. Using fixed heap size (max) instead.");
                        break 'space_overhead Box::new(FixedHeapSizeTrigger {
                            total_pages: max_pages,
                        });
                    }
                    Box::new(SpaceOverheadTrigger::new(
                        min_pages,
                        max_pages,
                        overhead_pct as f64 / 100.0,
                    ))
                }
                GCTriggerSelector::Delegated => {
                    <VM::VMCollection as crate::vm::Collection<VM>>::create_gc_trigger()
                }
            },
            options,
            request_flag: AtomicBool::new(false),
            nursery_scale: AtomicUsize::new(1),
            nursery_boost: AtomicUsize::new(1),
            scheduler,
            state,
        }
    }

    /// Set the nursery budget multiplier (see the `nursery_scale` field). Only affects a
    /// `Bounded` nursery; `Fixed` and `ProportionalBounded` nurseries are left untouched
    /// (an explicit pin stays authoritative; a proportional nursery already scales with the
    /// heap). Takes effect lazily at the next trigger check. `scale` is clamped to >= 1.
    pub fn set_nursery_scale(&self, scale: usize) {
        self.nursery_scale.store(scale.max(1), Ordering::Relaxed);
    }

    /// Set the survival-driven nursery multiplier (clamped to >= 1).
    pub fn set_nursery_boost(&self, boost: usize) {
        self.nursery_boost.store(boost.max(1), Ordering::Relaxed);
    }

    /// The current survival-driven nursery multiplier.
    pub fn nursery_boost(&self) -> usize {
        self.nursery_boost.load(Ordering::Relaxed)
    }

    /// Set the plan. This is called in `create_plan()` after we created a boxed plan.
    pub fn set_plan(&mut self, plan: &'static dyn Plan<VM = VM>) {
        self.plan.write(plan);
    }

    fn plan(&self) -> &dyn Plan<VM = VM> {
        unsafe { self.plan.assume_init() }
    }

    /// Request a GC.  Called by mutators when polling (during allocation) and when handling user
    /// GC requests (e.g. `System.gc();` in Java).
    fn request(&self) {
        if self.request_flag.load(Ordering::Relaxed) {
            return;
        }

        if !self.request_flag.swap(true, Ordering::Relaxed) {
            // `GCWorkScheduler::request_schedule_collection` needs to hold a mutex to communicate
            // with GC workers, which is expensive for functions like `poll`.  We use the atomic
            // flag `request_flag` to elide the need to acquire the mutex in subsequent calls.
            probe!(mmtk, gc_requested);
            self.scheduler.request_schedule_collection();
        }
    }

    /// Clear the "GC requested" flag so that mutators can trigger the next GC.
    /// Called by a GC worker when all mutators have come to a stop.
    pub fn clear_request(&self) {
        self.request_flag.store(false, Ordering::Relaxed);
    }

    /// A mutator has requested a collection, but not all mutators have stopped
    /// yet. The VM's active-pause flag must cover the interval after this flag
    /// is cleared, until mutators resume.
    pub(crate) fn is_collection_requested(&self) -> bool {
        self.request_flag.load(Ordering::Relaxed)
    }

    /// This method is called periodically by the allocation subsystem
    /// (by default, each time a page is consumed), and provides the
    /// collector with an opportunity to collect.
    ///
    /// Arguments:
    /// * `space_full`: Space request failed, must recover pages within 'space'.
    /// * `space`: The space that triggered the poll. This could `None` if the poll is not triggered by a space.
    pub fn poll(&self, space_full: bool, space: Option<&dyn Space<VM>>) -> bool {
        if !VM::VMCollection::is_collection_enabled() {
            return false;
        }

        let plan = self.plan();
        if self
            .policy
            .is_gc_required(space_full, space.map(|s| SpaceStats::new(s)), plan)
        {
            info!(
                "[POLL] {}{} ({}/{} pages)",
                if let Some(space) = space {
                    format!("{}: ", space.get_name())
                } else {
                    "".to_string()
                },
                "Triggering collection",
                plan.get_reserved_pages(),
                plan.get_total_pages(),
            );
            self.request();
            return true;
        }
        false
    }

    /// This method is called when the user manually requests a collection, such as `System.gc()` in Java.
    /// Returns true if a collection is actually requested.
    ///
    /// # Arguments
    /// * `force`: If true, we force a collection regardless of the settings. If false, we only trigger a collection if the settings allow it.
    /// * `exhaustive`: If true, we try to make the collection exhaustive (e.g. full heap collection). If false, the collection kind is determined internally.
    pub fn handle_user_collection_request(&self, force: bool, exhaustive: bool) -> bool {
        if !self.plan().constraints().collects_garbage {
            warn!("User attempted a collection request, but the plan can not do GC. The request is ignored.");
            return false;
        }

        if force || !*self.options.ignore_system_gc && VM::VMCollection::is_collection_enabled() {
            info!("User triggering collection");
            // TODO: this may not work reliably. If a GC has been triggered, this will not force it to be a full heap GC.
            if exhaustive {
                if let Some(gen) = self.plan().generational() {
                    gen.force_full_heap_collection();
                }
            }

            self.state
                .user_triggered_collection
                .store(true, Ordering::Relaxed);
            self.request();
            return true;
        }

        false
    }

    /// MMTK has requested stop-the-world activity (e.g., stw within a concurrent gc).
    // TODO: We should use this for concurrent GC. E.g. in concurrent Immix, when the initial mark is done, we
    // can use this function to immediately trigger the final mark pause. The current implementation uses
    // normal collection_required check, which may delay the final mark unnecessarily.
    #[allow(unused)]
    pub fn trigger_internal_collection_request(&self) {
        self.state
            .last_internal_triggered_collection
            .store(true, Ordering::Relaxed);
        self.state
            .internal_triggered_collection
            .store(true, Ordering::Relaxed);
        // TODO: The current `request()` is probably incorrect for internally triggered GC.
        // Consider removing functions related to "internal triggered collection".
        self.request();
        // TODO: Make sure this function works correctly for concurrent GC.
        unimplemented!()
    }

    pub fn should_do_stress_gc(&self) -> bool {
        Self::should_do_stress_gc_inner(&self.state, &self.options)
    }

    /// Check if we should do a stress GC now. If GC is initialized and the allocation bytes exceeds
    /// the stress factor, we should do a stress GC.
    pub(crate) fn should_do_stress_gc_inner(state: &GlobalState, options: &Options) -> bool {
        state.is_initialized()
            && (state.allocation_bytes.load(Ordering::SeqCst) > *options.stress_factor)
    }

    /// Check if the heap is full
    pub fn is_heap_full(&self) -> bool {
        self.policy.is_heap_full(self.plan())
    }

    /// Return upper bound of the nursery size (in number of bytes)
    pub fn get_max_nursery_bytes(&self) -> usize {
        self.max_nursery_bytes_with_boost(self.nursery_boost.load(Ordering::Relaxed))
    }

    /// The nursery upper bound (in pages) as it would be without the
    /// survival-driven boost. The difference to `get_max_nursery_pages` is the
    /// boosted part, also when a size cap has cut the boost short.
    pub fn get_unboosted_max_nursery_pages(&self) -> usize {
        crate::util::conversions::bytes_to_pages_up(self.max_nursery_bytes_with_boost(1))
    }

    fn max_nursery_bytes_with_boost(&self, boost: usize) -> usize {
        use crate::util::options::NurserySize;
        debug_assert!(self.plan().generational().is_some());
        match *self.options.nursery {
            NurserySize::Bounded { min, max } => {
                // A nursery budget that rivals the heap limit turns every GC into
                // a full-heap one via virtual_memory_exhausted() and can livelock
                // the allocation retry loop — the 16 MiB default nursery inside
                // the 32 MiB dynamic-heap floor did exactly that (heap frozen at
                // the floor, zero progress). Cap the budget at a quarter of the
                // CURRENT heap unconditionally: under the growable triggers the
                // cap relaxes as the heap grows, so a warmed-up heap still gets
                // the full scaled budget. The (capped) scaled `min` stays the floor
                // so the Bounded min..max contract (min <= max) holds at any heap
                // size.
                let scale = self.nursery_scale.load(Ordering::Relaxed);
                let scaled = max.saturating_mul(scale);
                let quarter_heap =
                    conversions::pages_to_bytes(self.policy.get_current_heap_size_in_pages()) / 4;
                let base = std::cmp::max(
                    self.scaled_bounded_min(min),
                    std::cmp::min(scaled, quarter_heap),
                );
                // The survival-driven boost multiplies the clamped
                // budget. A growing heap adds the boosted part as headroom
                // (SpaceOverheadTrigger), so it is capped by
                // MMTK_NURSERY_ADAPT_MAX_MB instead of the quarter-heap rule; a
                // fixed heap keeps the quarter-heap cap.
                if boost <= 1 {
                    base
                } else {
                    let cap = if self.policy.can_heap_size_grow() {
                        nursery_adapt_max_bytes()
                    } else {
                        quarter_heap
                    };
                    std::cmp::max(base, std::cmp::min(base.saturating_mul(boost), cap))
                }
            }
            NurserySize::ProportionalBounded { min: _, max } => {
                let heap_size_bytes =
                    conversions::pages_to_bytes(self.policy.get_current_heap_size_in_pages());
                let max_bytes = heap_size_bytes as f64 * max;
                let max_bytes = conversions::raw_align_up(max_bytes as usize, BYTES_IN_PAGE);
                if max_bytes > DEFAULT_MAX_NURSERY {
                    warn!("Proportional nursery with max size {} ({}) is larger than DEFAULT_MAX_NURSERY ({}). Use DEFAULT_MAX_NURSERY instead.", max, max_bytes, DEFAULT_MAX_NURSERY);
                    DEFAULT_MAX_NURSERY
                } else {
                    max_bytes
                }
            }
            NurserySize::Fixed(sz) => self.clamp_fixed_nursery(sz),
        }
    }

    /// The Bounded nursery's lower bound scaled by the domain count. When the
    /// heap cannot grow (a fixed heap, or a growable one at its maximum) it is
    /// capped at a quarter of the heap, never below the unscaled `min`. Without
    /// the cap the scaled minimum overrode the quarter-heap guard on the maximum:
    /// 27 domains under the default 2 MiB minimum asked for a 54 MiB nursery in a
    /// 64 MiB fixed heap, leaving the mature space almost nothing, and bytecode
    /// spawn-heavy programs ran out of memory. A heap that can still grow makes
    /// room instead, and capping there shrank the nursery of multi-domain
    /// programs early in the run (CLBG binarytrees, 16 domains, GenImmix: 0.87 s
    /// to 1.24 s), so growable heaps keep the uncapped scaled minimum.
    fn scaled_bounded_min(&self, min: usize) -> usize {
        let scaled_min = min.saturating_mul(self.nursery_scale.load(Ordering::Relaxed));
        if self.policy.can_heap_size_grow() {
            return scaled_min;
        }
        let quarter_heap =
            conversions::pages_to_bytes(self.policy.get_current_heap_size_in_pages()) / 4;
        std::cmp::min(scaled_min, std::cmp::max(quarter_heap, min))
    }

    // An explicit Fixed nursery gets the same quarter-heap guard as Bounded: a
    // pin at or above half the heap degenerates every collection into an
    // emergency full-heap GC (D5 grid finding: kb/binarytrees with Fixed
    // nurseries >= heap/2 under the dynamic floor stormed or hung). Applied in
    // BOTH getters so the Fixed min == max contract is preserved.
    fn clamp_fixed_nursery(&self, sz: usize) -> usize {
        let quarter_heap =
            conversions::pages_to_bytes(self.policy.get_current_heap_size_in_pages()) / 4;
        std::cmp::min(sz, std::cmp::max(quarter_heap, BYTES_IN_PAGE))
    }

    /// Return lower bound of the nursery size (in number of bytes)
    pub fn get_min_nursery_bytes(&self) -> usize {
        use crate::util::options::NurserySize;
        debug_assert!(self.plan().generational().is_some());
        match *self.options.nursery {
            NurserySize::Bounded { min, max: _ } => self.scaled_bounded_min(min),
            NurserySize::ProportionalBounded { min, max: _ } => {
                let min_bytes =
                    conversions::pages_to_bytes(self.policy.get_current_heap_size_in_pages())
                        as f64
                        * min;
                let min_bytes = conversions::raw_align_up(min_bytes as usize, BYTES_IN_PAGE);
                if min_bytes < DEFAULT_MIN_NURSERY {
                    warn!("Proportional nursery with min size {} ({}) is smaller than DEFAULT_MIN_NURSERY ({}). Use DEFAULT_MIN_NURSERY instead.", min, min_bytes, DEFAULT_MIN_NURSERY);
                    DEFAULT_MIN_NURSERY
                } else {
                    min_bytes
                }
            }
            NurserySize::Fixed(sz) => self.clamp_fixed_nursery(sz),
        }
    }

    /// Return upper bound of the nursery size (in number of pages)
    pub fn get_max_nursery_pages(&self) -> usize {
        crate::util::conversions::bytes_to_pages_up(self.get_max_nursery_bytes())
    }

    /// Return lower bound of the nursery size (in number of pages)
    pub fn get_min_nursery_pages(&self) -> usize {
        crate::util::conversions::bytes_to_pages_up(self.get_min_nursery_bytes())
    }
}

/// MMTK_NURSERY_ADAPT_MAX_MB, the largest boosted nursery on a
/// growing heap (default 1024).
fn nursery_adapt_max_bytes() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MMTK_NURSERY_ADAPT_MAX_MB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v >= 1)
            .unwrap_or(1024)
            << 20
    })
}

/// Provides statistics about the space. This is exposed to bindings, as it is used
/// in both [`crate::plan::Plan`] and [`GCTriggerPolicy`].
// This type exists so we do not need to expose the `Space` trait to the bindings.
pub struct SpaceStats<'a, VM: VMBinding>(pub(crate) &'a dyn Space<VM>);

impl<'a, VM: VMBinding> SpaceStats<'a, VM> {
    /// Create new SpaceStats.
    fn new(space: &'a dyn Space<VM>) -> Self {
        Self(space)
    }

    /// Get the number of reserved pages for the space.
    pub fn reserved_pages(&self) -> usize {
        self.0.reserved_pages()
    }

    // We may expose more methods to bindings if they need more information for implementing GC triggers.
    // But we should never expose `Space` itself.
}

/// This trait describes a GC trigger policy. A triggering policy have hooks to be informed about
/// GC start/end so they can collect some statistics about GC and allocation. The policy needs to
/// decide the (current) heap limit and decide whether a GC should be performed.
pub trait GCTriggerPolicy<VM: VMBinding>: Sync + Send {
    /// Inform the triggering policy that we have pending allocation.
    /// Any GC trigger policy with dynamic heap size should take this into account when calculating a new heap size.
    /// Failing to do so may result in unnecessay GCs, or result in an infinite loop if the new heap size
    /// can never accomodate the pending allocation.
    fn on_pending_allocation(&self, _pages: usize) {}
    /// Inform the triggering policy that a GC starts.
    fn on_gc_start(&self, _mmtk: &'static MMTK<VM>) {}
    /// Inform the triggering policy that a GC is about to start the release work. This is called
    /// in the global Release work packet. This means we assume a plan
    /// do not schedule any work that reclaims memory before the global `Release` work. The current plans
    /// satisfy this assumption: they schedule other release work in `plan.release()`.
    fn on_gc_release(&self, _mmtk: &'static MMTK<VM>) {}
    /// Inform the triggering policy that a GC ends.
    fn on_gc_end(&self, _mmtk: &'static MMTK<VM>) {}
    /// Is a GC required now? The GC trigger may implement its own heuristics to decide when
    /// a GC should be performed. However, we recommend the implementation to do its own checks
    /// first, and always call `plan.collection_required(space_full, space)` at the end as a fallback to see if the plan needs
    /// to do a GC.
    ///
    /// Arguments:
    /// * `space_full`: Is any space full?
    /// * `space`: The space that is full. The GC trigger may access some stats of the space.
    /// * `plan`: The reference to the plan in use.
    fn is_gc_required(
        &self,
        space_full: bool,
        space: Option<SpaceStats<VM>>,
        plan: &dyn Plan<VM = VM>,
    ) -> bool;
    /// Is current heap full?
    fn is_heap_full(&self, plan: &dyn Plan<VM = VM>) -> bool;
    /// Return the current heap size (in pages)
    fn get_current_heap_size_in_pages(&self) -> usize;
    /// Return the upper bound of heap size
    fn get_max_heap_size_in_pages(&self) -> usize;
    /// Can the heap size grow?
    fn can_heap_size_grow(&self) -> bool;
}

/// A simple GC trigger that uses a fixed heap size.
pub struct FixedHeapSizeTrigger {
    total_pages: usize,
}
impl<VM: VMBinding> GCTriggerPolicy<VM> for FixedHeapSizeTrigger {
    fn is_gc_required(
        &self,
        space_full: bool,
        space: Option<SpaceStats<VM>>,
        plan: &dyn Plan<VM = VM>,
    ) -> bool {
        // Let the plan decide
        plan.collection_required(space_full, space)
    }

    fn is_heap_full(&self, plan: &dyn Plan<VM = VM>) -> bool {
        // If reserved pages is larger than the total pages, the heap is full.
        plan.get_reserved_pages() > self.total_pages
    }

    fn get_current_heap_size_in_pages(&self) -> usize {
        self.total_pages
    }

    fn get_max_heap_size_in_pages(&self) -> usize {
        self.total_pages
    }

    fn can_heap_size_grow(&self) -> bool {
        false
    }
}

/// A simple stock-OCaml-style trigger: after each GC, size the heap to a fixed
/// multiple of the live set — `heap_limit = live × (1 + overhead)` — clamped to
/// `[min, max]`. Unlike MemBalancer (whose sqrt rule gives *sublinear* headroom and
/// underprovisions large-live-set programs), the headroom here is LINEAR in live, so
/// the heap always has room proportional to what is alive: few major GCs while RSS
/// still tracks the live set. This is exactly OCaml's `Gc.space_overhead`.
pub struct SpaceOverheadTrigger {
    min_heap_pages: usize,
    max_heap_pages: usize,
    /// Headroom factor: heap = live × (1 + overhead). (e.g. 1.0 => 2× live.)
    overhead: f64,
    current_heap_pages: AtomicUsize,
    /// A sliced cycle's FinalMark ran with its sweep deferred: resize from the
    /// cycle's marked bytes at the first GC end whose sweep has drained.
    resize_after_sweep: AtomicBool,
    /// Largest allocation request waiting for a GC, including its side metadata.
    /// The page resource clears a failed request before collection, so post-GC
    /// reservations alone cannot admit a request larger than the current limit.
    /// Keep the maximum actual request rather than pre-GC heap occupancy: dead
    /// objects must not become demand. A maximum also makes repeated retries
    /// idempotent. Several domains may need further GCs to admit all requests.
    pending_allocation_pages: AtomicUsize,
}
impl SpaceOverheadTrigger {
    fn new(min_heap_pages: usize, max_heap_pages: usize, overhead: f64) -> Self {
        Self {
            min_heap_pages,
            max_heap_pages,
            overhead,
            current_heap_pages: AtomicUsize::new(min_heap_pages),
            pending_allocation_pages: AtomicUsize::new(0),
            resize_after_sweep: AtomicBool::new(false),
        }
    }
}
impl<VM: VMBinding> GCTriggerPolicy<VM> for SpaceOverheadTrigger {
    fn on_pending_allocation(&self, pages: usize) {
        self.pending_allocation_pages
            .fetch_max(pages, Ordering::Relaxed);
    }

    fn is_gc_required(
        &self,
        space_full: bool,
        space: Option<SpaceStats<VM>>,
        plan: &dyn Plan<VM = VM>,
    ) -> bool {
        plan.collection_required(space_full, space)
    }

    fn on_gc_end(&self, mmtk: &'static MMTK<VM>) {
        // A nursery GC's `get_reserved_pages()` is transiently inflated (un-released
        // nursery + Immix block fragmentation), so a nursery-GC resize may only GROW
        // the limit, never shrink it — shrinking waits for a full GC, where
        // reserved ≈ the live set. The grow half cannot wait for a full GC: with
        // the limit frozen in between, a live set climbing past it keeps every
        // poll reporting "heap full" while nursery GCs reclaim nothing, and the
        // full GC that would lift the limit arrives as a storm (macro benches
        // with monotonically growing multi-GB live sets sat at the 32 MiB floor
        // making no progress).
        let full_gc = match mmtk.get_plan().generational() {
            Some(gen) => gen.last_collection_full_heap(),
            None => true,
        };
        // Size the heap to live × (1 + overhead), clamped to [min, max].
        let live = mmtk.get_plan().get_reserved_pages();
        // Per-domain nursery-scaling headroom (stock parity: stock's per-domain
        // minor arenas sit OUTSIDE the major-heap budget, so total capacity grows
        // with domain count without stealing mature room). Add the SCALED-UP
        // portion of the nursery budget — zero at scale=1, so single-domain heap
        // sizing is unchanged — plus its worst-case copy reserve, so a full
        // scaled nursery still passes virtual_memory_exhausted() and a minor GC
        // stays a minor GC (without the copy reserve, a tiny-live-set program
        // with a scaled budget degenerates to all-full-heap GCs — measured:
        // par_spectralnorm d=8 went 28 -> 671 fulls).
        let nursery_headroom_pages = if mmtk.get_plan().generational().is_some() {
            let effective = mmtk.gc_trigger.get_max_nursery_bytes();
            let base = match *mmtk.gc_trigger.options.nursery {
                crate::util::options::NurserySize::Bounded { min: _, max } => max,
                _ => effective,
            };
            let extra = effective.saturating_sub(base) as f64;
            conversions::bytes_to_pages_up(
                (extra * (1.0 + VM::VMObjectModel::VM_WORST_CASE_COPY_EXPANSION)) as usize,
            )
        } else {
            0
        };
        let live_target = ((live as f64) * (1.0 + self.overhead)) as usize + nursery_headroom_pages;
        // Admit the largest actual pending request, on top of what remains
        // reserved after collection. Moving plans may need a copy of its pages
        // too; retain that admission floor with little or no configured overhead.
        let demand = self.pending_allocation_pages.swap(0, Ordering::Relaxed);
        // A generational plan also needs room for its minimum nursery; less
        // headroom would force a full collection after nearly every refill.
        let allocation_pages = if mmtk.get_plan().generational().is_some() {
            std::cmp::max(demand, mmtk.gc_trigger.get_min_nursery_pages())
        } else {
            demand
        };
        let copy_expansion = if mmtk.get_plan().constraints().moves_objects {
            VM::VMObjectModel::VM_WORST_CASE_COPY_EXPANSION
        } else {
            0.0
        };
        let admission =
            live.saturating_add(((allocation_pages as f64) * (1.0 + copy_expansion)).ceil() as usize);
        let demand_target = if demand > 0 {
            std::cmp::max(
                ((live.saturating_add(demand) as f64) * (1.0 + self.overhead)) as usize,
                admission,
            )
        } else {
            0
        };
        let target = std::cmp::max(live_target, demand_target);
        let clamped = target.clamp(self.min_heap_pages, self.max_heap_pages);
        if let Some(c) = mmtk.get_plan().concurrent() {
            // Plans with sliced/concurrent major cycles. "reserved pages after
            // the pause" is NOT a live size while a cycle is in flight or its
            // sweep is deferred: it holds the unswept garbage and everything
            // promoted (born black) during the cycle, and it only grows between
            // slices. Sizing from it after every minor let the limit chase the
            // heap 1:1 (heap = 2.2 x reserved at every pause), so no cycle ever
            // felt pressure and the excursion compounded (eio_conc: 1 GB live,
            // 13-24 GB RSS). Rules here:
            //  - STW Full (marked == 0): swept live -> size from reserved, as
            //    before.
            //  - FinalMark of a sliced cycle: defer until its sweep drains, then
            //    size from the cycle's MARKED bytes, but never below what is
            //    still reserved plus the nursery headroom (the black-born pile
            //    is admitted once; the next cycle tests it and the limit comes
            //    back down).
            //  - Any other GC: the limit is only nudged up to keep allocation
            //    from failing (reserved + headroom), never multiplied. Pacing
            //    uses the limit frozen at the cycle's start (see
            //    ConcurrentPlan::cycle_start_heap_pages), so the nudge does not
            //    become runway.
            let marked = c.last_cycle_marked_bytes();
            let sweep_pending = !c.sweep_drained();
            let is_final_mark = full_gc && marked > 0;
            // Headroom above what is reserved: the runway the next (or the
            // in-flight) sliced cycle gets. Two nurseries of copy reserve at
            // least (nursery_headroom_pages is only the per-domain EXTRA over
            // the bounded max, zero at defaults — a floor of reserved alone
            // made the heap "full" on the next allocation and every cycle
            // degraded to a Full), or half the overhead of the marked live
            // set once a sliced cycle has measured it.
            let marked_pages = conversions::bytes_to_pages_up(marked);
            let nursery_pages =
                conversions::bytes_to_pages_up(mmtk.gc_trigger.get_max_nursery_bytes());
            let headroom = std::cmp::max(
                nursery_headroom_pages + 2 * nursery_pages,
                ((marked_pages as f64) * self.overhead * 0.5) as usize,
            );
            let floor = (live + headroom).clamp(self.min_heap_pages, self.max_heap_pages);
            if full_gc && !is_final_mark {
                self.current_heap_pages.store(clamped, Ordering::Relaxed);
                self.resize_after_sweep.store(false, Ordering::Relaxed);
            } else if is_final_mark && sweep_pending {
                self.resize_after_sweep.store(true, Ordering::Relaxed);
                self.current_heap_pages.fetch_max(floor, Ordering::Relaxed);
            } else if (is_final_mark || self.resize_after_sweep.load(Ordering::Relaxed))
                && !sweep_pending
            {
                let from_marked = ((marked_pages as f64) * (1.0 + self.overhead)) as usize
                    + nursery_headroom_pages;
                let t = std::cmp::max(from_marked, floor)
                    .clamp(self.min_heap_pages, self.max_heap_pages);
                self.current_heap_pages.store(t, Ordering::Relaxed);
                self.resize_after_sweep.store(false, Ordering::Relaxed);
            } else {
                self.current_heap_pages.fetch_max(floor, Ordering::Relaxed);
            }
            if demand > 0 {
                // During an unfinished cycle, reserved includes unswept garbage.
                // Admit the request without multiplying that occupancy and
                // overriding the cycle's frozen/marked-live sizing policy.
                self.current_heap_pages.fetch_max(
                    admission.clamp(self.min_heap_pages, self.max_heap_pages),
                    Ordering::Relaxed,
                );
            }
        } else if full_gc {
            self.current_heap_pages.store(clamped, Ordering::Relaxed);
        } else {
            self.current_heap_pages
                .fetch_max(clamped, Ordering::Relaxed);
        }
    }

    fn is_heap_full(&self, plan: &dyn Plan<VM = VM>) -> bool {
        plan.get_reserved_pages() > self.current_heap_pages.load(Ordering::Relaxed)
    }

    fn get_current_heap_size_in_pages(&self) -> usize {
        self.current_heap_pages.load(Ordering::Relaxed)
    }

    fn get_max_heap_size_in_pages(&self) -> usize {
        self.max_heap_pages
    }

    fn can_heap_size_grow(&self) -> bool {
        self.current_heap_pages.load(Ordering::Relaxed) < self.max_heap_pages
    }
}

use atomic_refcell::AtomicRefCell;
use std::time::Instant;

/// An implementation of MemBalancer (Optimal heap limits for reducing browser memory use, <https://dl.acm.org/doi/10.1145/3563323>)
/// We use MemBalancer to decide a heap limit between the min heap and the max heap.
/// The current implementation is a simplified version of mem balancer and it does not take collection/allocation speed into account,
/// and uses a fixed constant instead.
// TODO: implement a complete mem balancer.
pub struct MemBalancerTrigger {
    /// The min heap size
    min_heap_pages: usize,
    /// The max heap size
    max_heap_pages: usize,
    /// The current heap size
    current_heap_pages: AtomicUsize,
    /// The number of pending allocation pages. The allocation requests for them have failed, and a GC is triggered.
    /// We will need to take them into consideration so that the new heap size can accomodate those allocations.
    pending_pages: AtomicUsize,
    /// Statistics
    stats: AtomicRefCell<MemBalancerStats>,
}

#[derive(Copy, Clone, Debug)]
struct MemBalancerStats {
    // Allocation/collection stats in the previous estimation. We keep this so we can use them to smooth the current value
    /// Previous allocated memory in pages.
    allocation_pages_prev: Option<f64>,
    /// Previous allocation duration in secs
    allocation_time_prev: Option<f64>,
    /// Previous collected memory in pages
    collection_pages_prev: Option<f64>,
    /// Previous colleciton duration in secs
    collection_time_prev: Option<f64>,

    // Allocation/collection stats in this estimation.
    /// Allocated memory in pages
    allocation_pages: f64,
    /// Allocation duration in secs
    allocation_time: f64,
    /// Collected memory in pages (memory traversed during collection)
    collection_pages: f64,
    /// Collection duration in secs
    collection_time: f64,

    /// The time when this GC starts
    gc_start_time: Instant,
    /// The time when this GC ends
    gc_end_time: Instant,

    /// The live pages before we release memory.
    gc_release_live_pages: usize,
    /// The live pages at the GC end
    gc_end_live_pages: usize,
}

impl std::default::Default for MemBalancerStats {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            allocation_pages_prev: None,
            allocation_time_prev: None,
            collection_pages_prev: None,
            collection_time_prev: None,
            allocation_pages: 0f64,
            allocation_time: 0f64,
            collection_pages: 0f64,
            collection_time: 0f64,
            gc_start_time: now,
            gc_end_time: now,
            gc_release_live_pages: 0,
            gc_end_live_pages: 0,
        }
    }
}

use crate::plan::GenerationalPlan;

impl MemBalancerStats {
    // Collect mem stats for generational plans:
    // * We ignore nursery GCs.
    // * allocation = objects in mature space = promoted + pretentured = live pages in mature space before release - live pages at the end of last mature GC
    // * collection = live pages in mature space at the end of GC -  live pages in mature space before release

    fn generational_mem_stats_on_gc_start<VM: VMBinding>(
        &mut self,
        _plan: &dyn GenerationalPlan<VM = VM>,
    ) {
        // We don't need to do anything
    }
    fn generational_mem_stats_on_gc_release<VM: VMBinding>(
        &mut self,
        plan: &dyn GenerationalPlan<VM = VM>,
    ) {
        if !plan.is_current_gc_nursery() {
            self.gc_release_live_pages = plan.get_mature_reserved_pages();

            // Calculate the promoted pages (including pre tentured objects)
            let promoted = self
                .gc_release_live_pages
                .saturating_sub(self.gc_end_live_pages);
            self.allocation_pages = promoted as f64;
            trace!(
                "promoted = mature live before release {} - mature live at prev gc end {} = {}",
                self.gc_release_live_pages,
                self.gc_end_live_pages,
                promoted
            );
            trace!(
                "allocated pages (accumulated to) = {}",
                self.allocation_pages
            );
        }
    }
    /// Return true if we should compute a new heap limit. Only do so at the end of a mature GC
    fn generational_mem_stats_on_gc_end<VM: VMBinding>(
        &mut self,
        plan: &dyn GenerationalPlan<VM = VM>,
    ) -> bool {
        if !plan.is_current_gc_nursery() {
            self.gc_end_live_pages = plan.get_mature_reserved_pages();
            // Use live pages as an estimate for pages traversed during GC
            self.collection_pages = self.gc_end_live_pages as f64;
            trace!(
                "collected pages = mature live at gc end {} - mature live at gc release {} = {}",
                self.gc_release_live_pages,
                self.gc_end_live_pages,
                self.collection_pages
            );
            true
        } else {
            false
        }
    }

    // Collect mem stats for non generational plans
    // * allocation = live pages at the start of GC - live pages at the end of last GC
    // * collection = live pages at the end of GC - live pages before release

    fn non_generational_mem_stats_on_gc_start<VM: VMBinding>(&mut self, mmtk: &'static MMTK<VM>) {
        self.allocation_pages = mmtk
            .get_plan()
            .get_reserved_pages()
            .saturating_sub(self.gc_end_live_pages) as f64;
        trace!(
            "allocated pages = used {} - live in last gc {} = {}",
            mmtk.get_plan().get_reserved_pages(),
            self.gc_end_live_pages,
            self.allocation_pages
        );
    }
    fn non_generational_mem_stats_on_gc_release<VM: VMBinding>(&mut self, mmtk: &'static MMTK<VM>) {
        self.gc_release_live_pages = mmtk.get_plan().get_reserved_pages();
        trace!("live before release = {}", self.gc_release_live_pages);
    }
    fn non_generational_mem_stats_on_gc_end<VM: VMBinding>(&mut self, mmtk: &'static MMTK<VM>) {
        self.gc_end_live_pages = mmtk.get_plan().get_reserved_pages();
        trace!("live pages = {}", self.gc_end_live_pages);
        // Use live pages as an estimate for pages traversed during GC
        self.collection_pages = self.gc_end_live_pages as f64;
        trace!(
            "collected pages = live at gc end {} - live at gc release {} = {}",
            self.gc_release_live_pages,
            self.gc_end_live_pages,
            self.collection_pages
        );
    }
}

impl<VM: VMBinding> GCTriggerPolicy<VM> for MemBalancerTrigger {
    fn is_gc_required(
        &self,
        space_full: bool,
        space: Option<SpaceStats<VM>>,
        plan: &dyn Plan<VM = VM>,
    ) -> bool {
        // Let the plan decide
        plan.collection_required(space_full, space)
    }

    fn on_pending_allocation(&self, pages: usize) {
        self.pending_pages.fetch_add(pages, Ordering::SeqCst);
    }

    fn on_gc_start(&self, mmtk: &'static MMTK<VM>) {
        trace!("=== on_gc_start ===");
        self.access_stats(|stats| {
            stats.gc_start_time = Instant::now();
            stats.allocation_time += (stats.gc_start_time - stats.gc_end_time).as_secs_f64();
            trace!(
                "gc_start = {:?}, allocation_time = {}",
                stats.gc_start_time,
                stats.allocation_time
            );

            if let Some(plan) = mmtk.get_plan().generational() {
                stats.generational_mem_stats_on_gc_start(plan);
            } else {
                stats.non_generational_mem_stats_on_gc_start(mmtk);
            }
        });
    }

    fn on_gc_release(&self, mmtk: &'static MMTK<VM>) {
        trace!("=== on_gc_release ===");
        self.access_stats(|stats| {
            if let Some(plan) = mmtk.get_plan().generational() {
                stats.generational_mem_stats_on_gc_release(plan);
            } else {
                stats.non_generational_mem_stats_on_gc_release(mmtk);
            }
        });
    }

    fn on_gc_end(&self, mmtk: &'static MMTK<VM>) {
        trace!("=== on_gc_end ===");
        self.access_stats(|stats| {
            stats.gc_end_time = Instant::now();
            stats.collection_time += (stats.gc_end_time - stats.gc_start_time).as_secs_f64();
            trace!(
                "gc_end = {:?}, collection_time = {}",
                stats.gc_end_time,
                stats.collection_time
            );

            if let Some(plan) = mmtk.get_plan().generational() {
                if stats.generational_mem_stats_on_gc_end(plan) {
                    self.compute_new_heap_limit(
                        mmtk.get_plan().get_reserved_pages(),
                        // We reserve an extra of min nursery. This ensures that we will not trigger
                        // a full heap GC in the next GC (if available pages is smaller than min nursery, we will force a full heap GC)
                        mmtk.get_plan().get_collection_reserved_pages()
                            + mmtk.gc_trigger.get_min_nursery_pages(),
                        stats,
                    );
                }
            } else {
                stats.non_generational_mem_stats_on_gc_end(mmtk);
                self.compute_new_heap_limit(
                    mmtk.get_plan().get_reserved_pages(),
                    mmtk.get_plan().get_collection_reserved_pages(),
                    stats,
                );
            }
        });
        // Clear pending allocation pages at the end of GC, no matter we used it or not.
        self.pending_pages.store(0, Ordering::SeqCst);
    }

    fn is_heap_full(&self, plan: &dyn Plan<VM = VM>) -> bool {
        // If reserved pages is larger than the current heap size, the heap is full.
        plan.get_reserved_pages() > self.current_heap_pages.load(Ordering::Relaxed)
    }

    fn get_current_heap_size_in_pages(&self) -> usize {
        self.current_heap_pages.load(Ordering::Relaxed)
    }

    fn get_max_heap_size_in_pages(&self) -> usize {
        self.max_heap_pages
    }

    fn can_heap_size_grow(&self) -> bool {
        self.current_heap_pages.load(Ordering::Relaxed) < self.max_heap_pages
    }
}
impl MemBalancerTrigger {
    fn new(min_heap_pages: usize, max_heap_pages: usize) -> Self {
        Self {
            min_heap_pages,
            max_heap_pages,
            pending_pages: AtomicUsize::new(0),
            // start with min heap
            current_heap_pages: AtomicUsize::new(min_heap_pages),
            stats: AtomicRefCell::new(Default::default()),
        }
    }

    fn access_stats<F>(&self, mut f: F)
    where
        F: FnMut(&mut MemBalancerStats),
    {
        let mut stats = self.stats.borrow_mut();
        f(&mut stats);
    }

    fn compute_new_heap_limit(
        &self,
        live: usize,
        extra_reserve: usize,
        stats: &mut MemBalancerStats,
    ) {
        trace!("compute new heap limit: {:?}", stats);

        // Constants from the original paper
        const ALLOCATION_SMOOTH_FACTOR: f64 = 0.95;
        const COLLECTION_SMOOTH_FACTOR: f64 = 0.5;
        const TUNING_FACTOR: f64 = 0.2;

        // Smooth memory/time for allocation/collection
        let smooth = |prev: Option<f64>, cur, factor| {
            prev.map(|p| p * factor + cur * (1.0f64 - factor))
                .unwrap_or(cur)
        };
        let alloc_mem = smooth(
            stats.allocation_pages_prev,
            stats.allocation_pages,
            ALLOCATION_SMOOTH_FACTOR,
        );
        let alloc_time = smooth(
            stats.allocation_time_prev,
            stats.allocation_time,
            ALLOCATION_SMOOTH_FACTOR,
        );
        let gc_mem = smooth(
            stats.collection_pages_prev,
            stats.collection_pages,
            COLLECTION_SMOOTH_FACTOR,
        );
        let gc_time = smooth(
            stats.collection_time_prev,
            stats.collection_time,
            COLLECTION_SMOOTH_FACTOR,
        );
        trace!(
            "after smoothing, alloc mem = {}, alloc_time = {}",
            alloc_mem,
            alloc_time
        );
        trace!(
            "after smoothing, gc mem    = {}, gc_time    = {}",
            gc_mem,
            gc_time
        );

        // We got the smoothed stats. Now save the current stats as previous stats
        stats.allocation_pages_prev = Some(stats.allocation_pages);
        stats.allocation_pages = 0f64;
        stats.allocation_time_prev = Some(stats.allocation_time);
        stats.allocation_time = 0f64;
        stats.collection_pages_prev = Some(stats.collection_pages);
        stats.collection_pages = 0f64;
        stats.collection_time_prev = Some(stats.collection_time);
        stats.collection_time = 0f64;

        // Calculate the square root
        let e: f64 = if alloc_mem != 0f64 && gc_mem != 0f64 && alloc_time != 0f64 && gc_time != 0f64
        {
            let mut e = live as f64;
            e *= alloc_mem / alloc_time;
            e /= TUNING_FACTOR;
            e /= gc_mem / gc_time;
            e.sqrt()
        } else {
            // If any collected stat is abnormal, we use the fallback heuristics.
            (live as f64 * 4096f64).sqrt()
        };

        // Get pending allocations
        let pending_pages = self.pending_pages.load(Ordering::SeqCst);

        // This is the optimal heap limit due to mem balancer. We will need to clamp the value to the defined min/max range.
        let optimal_heap = live + e as usize + extra_reserve + pending_pages;
        trace!(
            "optimal = live {} + sqrt(live) {} + extra {}",
            live,
            e,
            extra_reserve
        );

        // The new heap size must be within min/max.
        let new_heap = optimal_heap.clamp(self.min_heap_pages, self.max_heap_pages);
        debug!(
            "MemBalander: new heap limit = {} pages (optimal = {}, clamped to [{}, {}])",
            new_heap, optimal_heap, self.min_heap_pages, self.max_heap_pages
        );
        self.current_heap_pages.store(new_heap, Ordering::Relaxed);
    }
}
