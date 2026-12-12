//! Byte-based memory accounting.
//!
//! The viewer limits memory in bytes, not in record counts, because records in
//! a large JSON file vary from a few bytes to hundreds of megabytes. Every
//! cache reports the bytes it holds to a [`ByteBudget`]. The budget itself only
//! counts; deciding what to evict is the job of the component that owns the
//! cache (see `record_store`).

/// Running total of allocated bytes against a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteBudget {
    limit: u64,
    used: u64,
}

impl ByteBudget {
    /// Creates a budget with the given limit in bytes.
    pub fn new(limit: u64) -> Self {
        Self { limit, used: 0 }
    }

    /// Current limit in bytes.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// Changes the limit. Callers are expected to evict afterwards when the
    /// budget is over its new limit.
    pub fn set_limit(&mut self, limit: u64) {
        self.limit = limit;
    }

    /// Bytes currently accounted for.
    pub fn used(&self) -> u64 {
        self.used
    }

    /// Bytes left before the limit is reached (zero when over budget).
    pub fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.used)
    }

    /// True when more bytes are accounted for than the limit allows.
    pub fn over_budget(&self) -> bool {
        self.used > self.limit
    }

    /// Adds bytes to the total.
    pub fn reserve(&mut self, bytes: u64) {
        self.used = self.used.saturating_add(bytes);
    }

    /// Removes bytes from the total.
    pub fn release(&mut self, bytes: u64) {
        self.used = self.used.saturating_sub(bytes);
    }

    /// Resets the total to zero without changing the limit.
    pub fn reset(&mut self) {
        self.used = 0;
    }
}

/// Central budget for the whole application.
///
/// Each tab reports how many bytes its record cache holds. The manager decides
/// which inactive tabs to release first and how much the active tab may keep,
/// following the eviction order in the specification: inactive tabs first, then
/// the active tab's least recently used records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryManager {
    total_limit: u64,
    tab_limit: u64,
}

/// One tab's usage, used to plan evictions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabUsage {
    /// Stable tab identifier.
    pub id: u64,
    /// Bytes held by the tab's record cache.
    pub used: u64,
}

/// What the application should do to stay inside the global budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPlan {
    /// Inactive tabs whose caches should be cleared, in release order.
    pub release_inactive: Vec<u64>,
    /// Budget the active tab's record cache may use after the releases.
    pub active_limit: u64,
    /// True when the active tab alone is still above its allowed budget.
    pub active_over_budget: bool,
}

impl MemoryManager {
    /// Creates a manager. The per-tab limit is clamped to the total limit.
    pub fn new(total_limit: u64, tab_limit: u64) -> Self {
        Self {
            total_limit,
            tab_limit: tab_limit.min(total_limit),
        }
    }

    /// Total budget in bytes.
    pub fn total_limit(&self) -> u64 {
        self.total_limit
    }

    /// Per-active-tab budget in bytes.
    pub fn tab_limit(&self) -> u64 {
        self.tab_limit
    }

    /// Changes both limits. The tab limit is clamped to the total limit.
    pub fn set_limits(&mut self, total_limit: u64, tab_limit: u64) {
        self.total_limit = total_limit;
        self.tab_limit = tab_limit.min(total_limit);
    }

    /// Total bytes used by the active and inactive tabs.
    pub fn total_used(active_used: u64, inactive: &[TabUsage]) -> u64 {
        inactive
            .iter()
            .fold(active_used, |total, tab| total.saturating_add(tab.used))
    }

    /// Plans the evictions needed to get back inside the budget.
    ///
    /// Inactive tabs are released largest first, because that frees the budget
    /// with the fewest lost snapshots. The active tab is never told to release
    /// everything; instead its budget is reduced and its own LRU evicts the
    /// least recently used records.
    pub fn plan(&self, active_used: u64, inactive: &[TabUsage]) -> MemoryPlan {
        let total = Self::total_used(active_used, inactive);
        if total <= self.total_limit {
            return MemoryPlan {
                release_inactive: Vec::new(),
                active_limit: self.tab_limit,
                active_over_budget: active_used > self.tab_limit,
            };
        }

        let mut order: Vec<TabUsage> = inactive.to_vec();
        order.sort_by(|left, right| {
            right
                .used
                .cmp(&left.used)
                .then_with(|| left.id.cmp(&right.id))
        });

        let mut release = Vec::new();
        let mut remaining_inactive = total.saturating_sub(active_used);
        let mut current = total;

        for tab in order {
            if current <= self.total_limit {
                break;
            }
            release.push(tab.id);
            current = current.saturating_sub(tab.used);
            remaining_inactive = remaining_inactive.saturating_sub(tab.used);
        }

        let available = self.total_limit.saturating_sub(remaining_inactive);
        let active_limit = self.tab_limit.min(available);
        MemoryPlan {
            release_inactive: release,
            active_limit,
            active_over_budget: active_used > active_limit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_up_and_down() {
        let mut budget = ByteBudget::new(100);
        assert_eq!(budget.remaining(), 100);
        budget.reserve(60);
        assert_eq!(budget.used(), 60);
        assert_eq!(budget.remaining(), 40);
        assert!(!budget.over_budget());
        budget.reserve(50);
        assert!(budget.over_budget());
        assert_eq!(budget.remaining(), 0);
        budget.release(70);
        assert_eq!(budget.used(), 40);
        assert!(!budget.over_budget());
    }

    #[test]
    fn lowering_the_limit_can_leave_the_budget_over() {
        let mut budget = ByteBudget::new(100);
        budget.reserve(80);
        budget.set_limit(10);
        assert!(budget.over_budget());
        budget.reset();
        assert_eq!(budget.used(), 0);
        assert!(!budget.over_budget());
    }

    #[test]
    fn release_never_underflows() {
        let mut budget = ByteBudget::new(10);
        budget.release(5);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn a_plan_inside_the_budget_releases_nothing() {
        let manager = MemoryManager::new(1000, 400);
        let plan = manager.plan(300, &[TabUsage { id: 1, used: 200 }]);
        assert!(plan.release_inactive.is_empty());
        assert_eq!(plan.active_limit, 400);
        assert!(!plan.active_over_budget);
    }

    #[test]
    fn a_plan_releases_the_largest_inactive_tab_first() {
        let manager = MemoryManager::new(1000, 400);
        let inactive = [
            TabUsage { id: 1, used: 200 },
            TabUsage { id: 2, used: 500 },
            TabUsage { id: 3, used: 100 },
        ];
        // 300 active + 800 inactive = 1100, so 100 bytes must be freed.
        let plan = manager.plan(300, &inactive);
        assert_eq!(plan.release_inactive, vec![2]);
        assert_eq!(plan.active_limit, 400);
        assert!(!plan.active_over_budget);
    }

    #[test]
    fn releasing_every_inactive_tab_shrinks_the_active_limit() {
        let manager = MemoryManager::new(500, 400);
        let inactive = [TabUsage { id: 1, used: 300 }, TabUsage { id: 2, used: 300 }];
        let plan = manager.plan(400, &inactive);
        assert_eq!(plan.release_inactive, vec![1, 2]);
        assert_eq!(plan.active_limit, 400);

        let manager = MemoryManager::new(300, 400);
        let plan = manager.plan(400, &inactive);
        assert_eq!(plan.release_inactive, vec![1, 2]);
        assert_eq!(plan.active_limit, 300);
        assert!(plan.active_over_budget);
    }

    #[test]
    fn changing_limits_clamps_the_tab_limit() {
        let mut manager = MemoryManager::new(1000, 500);
        manager.set_limits(200, 500);
        assert_eq!(manager.total_limit(), 200);
        assert_eq!(manager.tab_limit(), 200);
    }

    #[test]
    fn total_used_saturates() {
        let inactive = [TabUsage {
            id: 1,
            used: u64::MAX,
        }];
        assert_eq!(MemoryManager::total_used(1, &inactive), u64::MAX);
    }
}
