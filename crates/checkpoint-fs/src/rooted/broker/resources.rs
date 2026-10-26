//! Admission headroom for the bounded linked archive's retained descriptors.
use super::*;

const SCRATCH_DESCRIPTORS: u64 = 64;
const MAX_OBSERVED_DESCRIPTORS: usize = 8192;

/// Observed process limits and conservative inventory-derived descriptor demand.
/// This is an admission check, not a reservation against later allocation
/// failure, other threads, or changes made by the trusted broker/administrator.
#[derive(Clone, Copy, Debug)]
pub struct LinkedDescriptorBudget {
    pub soft_limit: Option<u64>,
    pub hard_limit: Option<u64>,
    pub observed_open: u64,
    pub additional_held: u64,
    pub scratch: u64,
    pub required: u64,
}

/// Before publishing archives or admitting effects, keep enough descriptor
/// headroom to retain every observed file/directory plus bounded scratch.
/// No held source witness is discarded to fit an insufficient process limit.
pub fn check_linked_descriptor_budget(
    additional_held: u64,
) -> Result<LinkedDescriptorBudget, CheckpointError> {
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    let mut observed_open = 0u64;
    // The directory iterator itself is conservatively included. Refuse an
    // unexpectedly large inherited descriptor surface rather than scanning
    // an unbounded process table or pretending a partial count is complete.
    let descriptors = std::fs::read_dir("/proc/self/fd").map_err(|_| {
        refused(
            "fs/broker-descriptor-budget",
            "cannot inspect broker descriptor demand",
        )
    })?;
    for entry in descriptors.take(MAX_OBSERVED_DESCRIPTORS + 1) {
        let entry = entry.map_err(|_| {
            refused(
                "fs/broker-descriptor-budget",
                "cannot enumerate broker descriptors",
            )
        })?;
        if entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .is_none()
            || observed_open >= MAX_OBSERVED_DESCRIPTORS as u64
        {
            return Err(refused(
                "fs/broker-descriptor-budget",
                "broker descriptor observation exceeds bounded inventory",
            ));
        }
        observed_open += 1;
    }
    let required = observed_open
        .checked_add(additional_held)
        .and_then(|value| value.checked_add(SCRATCH_DESCRIPTORS))
        .ok_or_else(|| {
            refused(
                "fs/broker-descriptor-budget",
                "broker descriptor demand overflow",
            )
        })?;
    let budget = LinkedDescriptorBudget {
        soft_limit: limit.current,
        hard_limit: limit.maximum,
        observed_open,
        additional_held,
        scratch: SCRATCH_DESCRIPTORS,
        required,
    };
    if limit.current.is_some_and(|available| required > available) {
        return Err(checkpoint_format::error::refusal(
            "fs/broker-descriptor-budget",
            "linked archive cannot retain all source witnesses within the process descriptor limit",
            JsonObject::from([
                (
                    "soft_limit",
                    JsonValue::from(limit.current.unwrap().to_string()),
                ),
                ("observed_open", JsonValue::from(observed_open.to_string())),
                (
                    "additional_held",
                    JsonValue::from(additional_held.to_string()),
                ),
                ("scratch", JsonValue::from(SCRATCH_DESCRIPTORS.to_string())),
                ("required", JsonValue::from(required.to_string())),
            ]),
        ));
    }
    Ok(budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_demand_includes_every_retained_witness_and_checked_headroom() {
        let budget = check_linked_descriptor_budget(17).unwrap();
        assert!(budget.observed_open >= 3);
        assert_eq!(budget.additional_held, 17);
        assert_eq!(budget.scratch, 64);
        assert_eq!(budget.required, budget.observed_open + 17 + 64);
        assert!(check_linked_descriptor_budget(u64::MAX).is_err());
    }

    #[test]
    fn retained_rooted_directories_add_one_descriptor_each_without_ancestor_chains() {
        const CHILD: &str = "CHECKPOINT_DIRECTORY_DESCRIPTOR_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let path = std::env::temp_dir().join(format!("linked-fd-depth-{}", std::process::id()));
            let deep = path.join("a/b/c/d/e/f/g/h/i/j/k/l");
            std::fs::create_dir_all(&deep).unwrap();
            let before = check_linked_descriptor_budget(0).unwrap().observed_open;
            let witnesses: Vec<_> = (0..5)
                .map(|_| crate::PlatformRootedDir::open(&deep).unwrap())
                .collect();
            let retained = check_linked_descriptor_budget(0).unwrap().observed_open;
            assert_eq!(retained, before + witnesses.len() as u64);
            drop(witnesses);
            assert_eq!(
                check_linked_descriptor_budget(0).unwrap().observed_open,
                before
            );
            std::fs::remove_dir_all(path).unwrap();
            return;
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "rooted::broker::resources::tests::retained_rooted_directories_add_one_descriptor_each_without_ancestor_chains", "--nocapture"])
            .env(CHILD, "1").output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    }

    #[test]
    fn low_process_limit_refuses_without_changing_parent_limits() {
        const CHILD: &str = "CHECKPOINT_DESCRIPTOR_BUDGET_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let original = rustix::process::getrlimit(rustix::process::Resource::Nofile);
            rustix::process::setrlimit(
                rustix::process::Resource::Nofile,
                rustix::process::Rlimit {
                    current: Some(64),
                    maximum: original.maximum,
                },
            )
            .unwrap();
            let failure = check_linked_descriptor_budget(128).unwrap_err();
            assert_eq!(failure.code, "fs/broker-descriptor-budget");
            return;
        }
        let original = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "rooted::broker::resources::tests::low_process_limit_refuses_without_changing_parent_limits", "--nocapture"])
            .env(CHILD, "1").output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        assert_eq!(
            rustix::process::getrlimit(rustix::process::Resource::Nofile),
            original
        );
    }
}
