//! Which GPU to use, and whether to use its ray tracing: the decision only, as plain
//! functions over plain data. `device.rs` asks Vulkan about every GPU and fills in
//! [`GpuCandidate`]s; keeping the choice apart means tests can check it for machines we do
//! not own (no GPU needed).

use ash::vk;

/// What the developer asked for with environment variables. Not a player setting: both
/// exist to test one machine as if it were another.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuPreferences {
    /// `LIGHTGO_GPU=intel`: only GPUs whose name contains this (case does not matter).
    pub name: Option<String>,
    /// `LIGHTGO_RT=off`: do not use ray tracing, even where the GPU has it. The device is
    /// then created *without* the ray tracing extensions, so the validation layer reports
    /// any use of them that slipped into the ray-free path, as on a GPU without them.
    pub no_ray_tracing: bool,
}

impl GpuPreferences {
    /// Read `LIGHTGO_GPU` and `LIGHTGO_RT`.
    pub fn from_env() -> Self {
        let var = |name| std::env::var(name).ok();
        Self::parse(var("LIGHTGO_GPU").as_deref(), var("LIGHTGO_RT").as_deref())
    }

    fn parse(gpu: Option<&str>, rt: Option<&str>) -> Self {
        let name = gpu.map(str::trim).filter(|n| !n.is_empty());
        let no_ray_tracing = match rt.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("off" | "0" | "false" | "no") => true,
            None | Some("" | "on" | "1" | "true" | "yes" | "auto") => false,
            Some(other) => {
                log::warn!("LIGHTGO_RT={other:?} is not on or off: ignored");
                false
            }
        };
        Self {
            name: name.map(str::to_owned),
            no_ray_tracing,
        }
    }
}

/// What a usable GPU can do, as far as the choice cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuCaps {
    /// `Err`: what is missing for hardware ray tracing (for the log).
    pub ray_tracing: Result<(), String>,
    /// One queue family can both draw and present.
    pub single_queue_family: bool,
}

/// One GPU of this machine.
#[derive(Debug, Clone)]
pub struct GpuCandidate {
    pub name: String,
    pub device_type: vk::PhysicalDeviceType,
    /// `Err`: why LightGo cannot run on it at all.
    pub caps: Result<GpuCaps, String>,
}

/// Should the renderer use this GPU's ray tracing? `Err` says why not.
///
/// The one place for this decision. Today: yes, if the GPU has it and nobody switched it
/// off. "Has it" is not the same as "is good at it": some drivers offer the extensions on
/// cards without ray tracing cores and emulate them in ordinary shaders, many times slower
/// than the raster-only renderer. If we ever want to leave rays off there (by a list of
/// cards, or a small speed test), the rule belongs here.
pub fn use_ray_tracing(caps: &GpuCaps, prefs: &GpuPreferences) -> Result<(), String> {
    if prefs.no_ray_tracing {
        return Err("switched off by LIGHTGO_RT".into());
    }
    caps.ray_tracing.clone()
}

/// The index of the best candidate, or the reason each one was rejected (one line each).
pub fn choose_gpu(candidates: &[GpuCandidate], prefs: &GpuPreferences) -> Result<usize, String> {
    let mut best: Option<(Rank, usize)> = None;
    let mut rejected = String::new();
    for (i, gpu) in candidates.iter().enumerate() {
        let verdict = match &gpu.caps {
            Ok(_) if !name_matches(&gpu.name, prefs) => Err(format!(
                "not the one asked for with LIGHTGO_GPU={}",
                prefs.name.as_deref().unwrap_or_default()
            )),
            Ok(caps) => Ok(rank(gpu.device_type, caps, prefs)),
            Err(reason) => Err(reason.clone()),
        };
        match verdict {
            // Strictly greater: of two equal GPUs the first one listed wins.
            Ok(rank) if best.is_none_or(|(b, _)| rank > b) => best = Some((rank, i)),
            Ok(_) => {}
            Err(reason) => rejected.push_str(&format!("  - {}: {reason}\n", gpu.name)),
        }
    }
    best.map(|(_, i)| i).ok_or(rejected)
}

fn name_matches(name: &str, prefs: &GpuPreferences) -> bool {
    prefs
        .name
        .as_ref()
        .is_none_or(|part| name.to_lowercase().contains(&part.to_lowercase()))
}

/// Compared field by field, most important first (tuples order like words in a
/// dictionary): the kind of GPU, then usable ray tracing, then a single queue family.
type Rank = (u8, bool, bool);

fn rank(ty: vk::PhysicalDeviceType, caps: &GpuCaps, prefs: &GpuPreferences) -> Rank {
    // Discrete GPUs have their own fast memory and far more compute. That beats ray
    // tracing support on purpose: an older gaming card draws the raster-only picture much
    // faster than an integrated GPU traces rays.
    let kind = match ty {
        vk::PhysicalDeviceType::DISCRETE_GPU => 3,
        vk::PhysicalDeviceType::INTEGRATED_GPU => 2,
        vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
        _ => 0, // CPU emulation and unknown kinds
    };
    (
        kind,
        use_ray_tracing(caps, prefs).is_ok(),
        caps.single_queue_family,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISCRETE: vk::PhysicalDeviceType = vk::PhysicalDeviceType::DISCRETE_GPU;
    const INTEGRATED: vk::PhysicalDeviceType = vk::PhysicalDeviceType::INTEGRATED_GPU;

    fn gpu(name: &str, device_type: vk::PhysicalDeviceType, rays: bool) -> GpuCandidate {
        GpuCandidate {
            name: name.to_owned(),
            device_type,
            caps: Ok(GpuCaps {
                ray_tracing: if rays { Ok(()) } else { Err("no rays".into()) },
                single_queue_family: true,
            }),
        }
    }

    fn unusable(name: &str, reason: &str) -> GpuCandidate {
        GpuCandidate {
            caps: Err(reason.to_owned()),
            ..gpu(name, DISCRETE, true)
        }
    }

    #[test]
    fn discrete_first_then_ray_tracing() {
        let auto = GpuPreferences::default();
        // The dev laptop, in both orders Vulkan may list it.
        let intel = gpu("Intel(R) Graphics (ADL GT2)", INTEGRATED, false);
        let rtx = gpu("NVIDIA GeForce RTX 4060 Laptop GPU", DISCRETE, true);
        assert_eq!(choose_gpu(&[intel.clone(), rtx.clone()], &auto), Ok(1));
        assert_eq!(choose_gpu(&[rtx.clone(), intel.clone()], &auto), Ok(0));
        // An old gaming card beats an integrated GPU that has ray tracing.
        let gtx = gpu("NVIDIA GeForce GTX 1060", DISCRETE, false);
        let radeon = gpu("AMD Radeon 680M", INTEGRATED, true);
        assert_eq!(choose_gpu(&[radeon.clone(), gtx.clone()], &auto), Ok(1));
        // Of two of a kind, the one with ray tracing.
        assert_eq!(choose_gpu(&[gtx.clone(), rtx.clone()], &auto), Ok(1));
        assert_eq!(choose_gpu(&[intel.clone(), radeon], &auto), Ok(1));
        // A GPU without ray tracing alone in the machine is accepted.
        assert_eq!(choose_gpu(&[intel], &auto), Ok(0));
        // All the same: the first.
        assert_eq!(choose_gpu(&[rtx.clone(), rtx], &auto), Ok(0));
    }

    #[test]
    fn unusable_gpus_are_never_chosen_and_say_why() {
        let auto = GpuPreferences::default();
        let old = unusable("Old card", "does not support Vulkan 1.3");
        let intel = gpu("Intel", INTEGRATED, false);
        assert_eq!(choose_gpu(&[old.clone(), intel], &auto), Ok(1));
        let error = choose_gpu(&[old], &auto).unwrap_err();
        assert_eq!(error, "  - Old card: does not support Vulkan 1.3\n");
        assert_eq!(choose_gpu(&[], &auto), Err(String::new()));
    }

    #[test]
    fn the_name_switch_picks_and_reports() {
        let gpus = [
            gpu("Intel(R) Graphics (ADL GT2)", INTEGRATED, false),
            gpu("NVIDIA GeForce RTX 4060 Laptop GPU", DISCRETE, true),
        ];
        let named = |name| GpuPreferences::parse(Some(name), None);
        assert_eq!(choose_gpu(&gpus, &named("intel")), Ok(0));
        assert_eq!(choose_gpu(&gpus, &named(" rtx 4060 ")), Ok(1));
        assert_eq!(choose_gpu(&gpus, &named("")), Ok(1), "empty = no wish");
        // A typo is an error, not a silent run on another GPU.
        let error = choose_gpu(&gpus, &named("amd")).unwrap_err();
        assert_eq!(error.lines().count(), 2);
        assert!(error.contains("LIGHTGO_GPU=amd"), "{error}");
    }

    #[test]
    fn ray_tracing_can_be_switched_off() {
        let caps = |rays| gpu("x", DISCRETE, rays).caps.unwrap();
        let off = GpuPreferences::parse(None, Some(" OFF "));
        assert!(off.no_ray_tracing);
        assert!(
            use_ray_tracing(&caps(true), &off)
                .unwrap_err()
                .contains("LIGHTGO_RT")
        );
        for on in [None, Some("on"), Some("1"), Some(""), Some("maybe")] {
            let prefs = GpuPreferences::parse(None, on);
            assert_eq!(use_ray_tracing(&caps(true), &prefs), Ok(()), "{on:?}");
            assert_eq!(use_ray_tracing(&caps(false), &prefs), Err("no rays".into()));
        }
        // Without rays the two kinds still rank discrete first.
        let gpus = [gpu("i", INTEGRATED, true), gpu("d", DISCRETE, true)];
        assert_eq!(choose_gpu(&gpus, &off), Ok(1));
    }
}
