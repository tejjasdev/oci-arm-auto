//! Safety checks that run before anything is launched: stay inside the Always Free allowance and
//! never create a second A1 instance by accident.

use crate::api::{A1_FLEX, InstanceSummary};

/// Always Free Ampere A1 allowance for the whole tenancy (since 15 June 2026).
pub const FREE_OCPUS: f32 = 2.0;
/// Always Free Ampere A1 memory for the whole tenancy, in GB.
pub const FREE_MEMORY_GB: f32 = 12.0;
/// Always Free block storage (boot + block volumes together), in GB.
pub const FREE_STORAGE_GB: u64 = 200;
/// Smallest boot volume OCI accepts, in GB.
pub const MIN_BOOT_VOLUME_GB: u64 = 47;

/// What the user asked for, as far as the allowance is concerned.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Request {
    /// OCPUs of the new instance.
    pub ocpus: f32,
    /// Memory of the new instance, in GB.
    pub memory_gb: f32,
    /// Boot volume of the new instance, in GB (`None` = Oracle's default, 50).
    pub boot_volume_gb: Option<u64>,
}

/// Reject sizes that would leave the Always Free allowance. Returns every problem at once.
pub fn check_request(request: &Request) -> Result<(), String> {
    let mut problems = Vec::new();
    if request.ocpus <= 0.0 || request.memory_gb <= 0.0 {
        problems.push("OCPUS and MEMORY_GB must be above 0".to_owned());
    }
    if request.ocpus > FREE_OCPUS {
        problems.push(format!(
            "OCPUS={} is above the Always Free allowance of {FREE_OCPUS}",
            request.ocpus
        ));
    }
    if request.memory_gb > FREE_MEMORY_GB {
        problems.push(format!(
            "MEMORY_GB={} is above the Always Free allowance of {FREE_MEMORY_GB}",
            request.memory_gb
        ));
    }
    if let Some(gb) = request.boot_volume_gb {
        if gb < MIN_BOOT_VOLUME_GB {
            problems.push(format!(
                "BOOT_VOLUME_GB={gb} is below the minimum of {MIN_BOOT_VOLUME_GB}"
            ));
        }
        if gb > FREE_STORAGE_GB {
            problems.push(format!(
                "BOOT_VOLUME_GB={gb} is above the Always Free storage of {FREE_STORAGE_GB}"
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

/// An instance that still exists, i.e. still counts against limits and still bills if over them.
fn is_live(instance: &InstanceSummary) -> bool {
    !matches!(
        instance.lifecycle_state.as_deref(),
        Some("TERMINATING" | "TERMINATED")
    )
}

/// The A1 instances that exist in the list.
pub fn live_a1(instances: &[InstanceSummary]) -> Vec<&InstanceSummary> {
    instances
        .iter()
        .filter(|i| i.shape.as_deref() == Some(A1_FLEX) && is_live(i))
        .collect()
}

fn describe(instance: &InstanceSummary) -> String {
    let size = instance
        .shape_config
        .as_ref()
        .map(|c| {
            format!(
                ", {} OCPU / {} GB",
                c.ocpus.unwrap_or_default(),
                c.memory_in_gbs.unwrap_or_default()
            )
        })
        .unwrap_or_default();
    format!(
        "{} ({}{size}) {}",
        instance.display_name.as_deref().unwrap_or("unnamed"),
        instance.lifecycle_state.as_deref().unwrap_or("?"),
        instance.id
    )
}

/// Refuse to start when an A1 instance already exists and another one would go past the
/// allowance (or, most likely, is the instance a previous run already caught).
///
/// With `allow_over_free` only the "same name" case is refused.
pub fn check_existing(
    instances: &[InstanceSummary],
    request: &Request,
    display_name: &str,
    allow_over_free: bool,
) -> Result<(), String> {
    let existing = live_a1(instances);
    if existing.is_empty() {
        return Ok(());
    }
    let used_ocpus: f32 = existing
        .iter()
        .filter_map(|i| i.shape_config.as_ref()?.ocpus)
        .sum();
    let used_memory: f32 = existing
        .iter()
        .filter_map(|i| i.shape_config.as_ref()?.memory_in_gbs)
        .sum();
    let same_name = existing
        .iter()
        .any(|i| i.display_name.as_deref() == Some(display_name));
    let over = !allow_over_free
        && (used_ocpus + request.ocpus > FREE_OCPUS
            || used_memory + request.memory_gb > FREE_MEMORY_GB);
    if !over && !same_name {
        return Ok(());
    }
    let list: Vec<_> = existing
        .iter()
        .map(|i| format!("  - {}", describe(i)))
        .collect();
    let why = if same_name {
        "An instance with this DISPLAY_NAME already exists, so an earlier run probably already caught one."
    } else {
        "Another one would go over the Always Free allowance (2 OCPU / 12 GB in total)."
    };
    Err(format!(
        "A1 instance(s) already exist in this compartment:\n{}\n{why}",
        list.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ShapeInfo;

    fn request() -> Request {
        Request {
            ocpus: 2.0,
            memory_gb: 12.0,
            boot_volume_gb: Some(140),
        }
    }

    fn instance(name: &str, state: &str, ocpus: f32, memory: f32) -> InstanceSummary {
        InstanceSummary {
            id: format!("ocid1.instance.oc1..{name}"),
            display_name: Some(name.into()),
            lifecycle_state: Some(state.into()),
            shape: Some(A1_FLEX.into()),
            shape_config: Some(ShapeInfo {
                ocpus: Some(ocpus),
                memory_in_gbs: Some(memory),
            }),
        }
    }

    #[test]
    fn the_wanted_size_is_inside_the_allowance() {
        assert!(check_request(&request()).is_ok());
    }

    #[test]
    fn oversize_requests_are_rejected_with_every_reason() {
        let err = check_request(&Request {
            ocpus: 4.0,
            memory_gb: 24.0,
            boot_volume_gb: Some(250),
        })
        .unwrap_err();
        assert!(err.contains("OCPUS=4"), "{err}");
        assert!(err.contains("MEMORY_GB=24"), "{err}");
        assert!(err.contains("BOOT_VOLUME_GB=250"), "{err}");
        assert!(
            check_request(&Request {
                boot_volume_gb: Some(10),
                ..request()
            })
            .is_err()
        );
    }

    #[test]
    fn no_instances_is_fine() {
        assert!(check_existing(&[], &request(), "arm-free-1", false).is_ok());
    }

    #[test]
    fn terminated_instances_do_not_count() {
        let list = [instance("old", "TERMINATED", 2.0, 12.0)];
        assert!(check_existing(&list, &request(), "arm-free-1", false).is_ok());
    }

    #[test]
    fn a_second_full_size_instance_is_refused() {
        let list = [instance("other", "RUNNING", 2.0, 12.0)];
        let err = check_existing(&list, &request(), "arm-free-1", false).unwrap_err();
        assert!(err.contains("over the Always Free"), "{err}");
    }

    #[test]
    fn the_override_skips_only_the_allowance_check() {
        let list = [instance("other", "RUNNING", 2.0, 12.0)];
        assert!(check_existing(&list, &request(), "arm-free-1", true).is_ok());
        let same = [instance("arm-free-1", "RUNNING", 2.0, 12.0)];
        assert!(check_existing(&same, &request(), "arm-free-1", true).is_err());
    }

    #[test]
    fn a_stopped_instance_still_counts() {
        let list = [instance("other", "STOPPED", 1.0, 6.0)];
        assert!(check_existing(&list, &request(), "arm-free-1", false).is_err());
    }

    #[test]
    fn a_small_second_instance_that_fits_is_allowed() {
        let list = [instance("other", "RUNNING", 1.0, 6.0)];
        let small = Request {
            ocpus: 1.0,
            memory_gb: 6.0,
            boot_volume_gb: None,
        };
        assert!(check_existing(&list, &small, "arm-free-1", false).is_ok());
    }

    #[test]
    fn same_name_means_it_was_already_caught() {
        let list = [instance("arm-free-1", "PROVISIONING", 1.0, 6.0)];
        let small = Request {
            ocpus: 1.0,
            memory_gb: 6.0,
            boot_volume_gb: None,
        };
        let err = check_existing(&list, &small, "arm-free-1", false).unwrap_err();
        assert!(err.contains("already caught"), "{err}");
    }

    #[test]
    fn other_shapes_are_ignored() {
        let mut micro = instance("micro", "RUNNING", 1.0, 1.0);
        micro.shape = Some("VM.Standard.E2.1.Micro".into());
        assert!(check_existing(&[micro], &request(), "arm-free-1", false).is_ok());
    }
}
