//! The subcommands.

use anyhow::Result;
use oci_arm_catcher_core::{A1_FLEX, Api as _, Client, Error, catcher, guard};
use oci_arm_catcher_core::{DEFAULT_PROFILE, Profile};

use crate::args::{Args, Command, CommonArgs, DiscoverArgs, LaunchArgs};
use crate::exit::UsageError;
use crate::settings::{self, EnvFile};
use crate::ui::{self, Console};
use crate::{lock, notify};

pub fn run(args: &Args) -> Result<()> {
    let (env_path, env_file) = settings::load_env_file(&args.common)?;
    let env_path = env_path.as_deref();
    match &args.command {
        None => catch(&args.launch, &args.common, &env_file, env_path),
        Some(Command::Run(launch)) => {
            catch(&launch.or(&args.launch), &args.common, &env_file, env_path)
        }
        Some(Command::Check) => check(&args.common, &env_file),
        Some(Command::Discover(discover)) => self::discover(discover, &args.common, &env_file),
    }
}

/// Where the API credentials came from, for the header line. Never the credentials themselves.
fn credential_source(common: &CommonArgs, env_file: &EnvFile) -> String {
    match settings::profile_from_env(env_file) {
        Ok(Some(_)) => "OCI_* settings (environment / .env)".to_owned(),
        _ => match &common.oci_config {
            Some(path) => format!("{} [{}]", path.display(), common.profile),
            None => format!("~/.oci/config [{}]", common.profile),
        },
    }
}

fn client(common: &CommonArgs, env_file: &EnvFile) -> Result<Client> {
    let profile = match settings::profile_from_env(env_file)? {
        Some(profile) => profile,
        None => {
            let path = match &common.oci_config {
                Some(path) => path.clone(),
                None => Profile::default_path().ok_or_else(|| {
                    UsageError::new(
                        "cannot find your home directory; set OCI_* in .env or pass --oci-config",
                    )
                })?,
            };
            Profile::load(&path, &common.profile).map_err(usage_if_local)?
        }
    };
    if let Some(warning) = settings::key_permission_warning(&profile.key_file) {
        eprintln!("{}", ui::yellow(&warning));
    }
    oci_arm_catcher_core::connect(&profile).map_err(usage_if_local)
}

/// A broken config file or key is the user's to fix, like a bad flag.
fn usage_if_local(error: Error) -> anyhow::Error {
    match error {
        Error::Config { .. } | Error::Key { .. } => UsageError::new(error.to_string()).into(),
        other => other.into(),
    }
}

fn catch(
    launch: &LaunchArgs,
    common: &CommonArgs,
    env_file: &EnvFile,
    env_path: Option<&std::path::Path>,
) -> Result<()> {
    let plan = settings::plan(launch, env_file)?;
    let telegram = settings::telegram(env_file)?;
    let allow_over_free = settings::allow_over_free(env_file);
    // Taken before the first request: a second copy must not even start.
    let _lock = lock::acquire()?;
    let client = client(common, env_file)?;

    println!(
        "{}",
        ui::dim(&format!(
            "=== oci-arm-catcher {} ===",
            env!("CARGO_PKG_VERSION")
        ))
    );
    if let Some(path) = env_path {
        println!("{}", ui::dim(&format!("Settings: {}", path.display())));
    }
    println!(
        "{}",
        ui::dim(&format!(
            "Credentials: {}",
            credential_source(common, env_file)
        ))
    );
    if common.profile != DEFAULT_PROFILE && settings::profile_from_env(env_file)?.is_none() {
        println!("{}", ui::dim(&format!("Profile: {}", common.profile)));
    }
    let d = &plan.details;
    println!(
        "Region: {}  |  {A1_FLEX}  |  OCPU: {}  |  RAM: {} GB",
        client.region(),
        d.shape_config.ocpus,
        d.shape_config.memory_in_gbs
    );
    if let Some(gb) = d.source_details.boot_volume_size_in_gbs {
        println!("Boot volume: {gb} GB");
    }
    let ads = format!(
        "Availability domain{}: {}",
        if plan.availability_domains.len() > 1 {
            "s (rotating)"
        } else {
            ""
        },
        plan.availability_domains.join(", ")
    );
    println!("{}", ui::dim(&ads));
    // Best effort: a policy that hides region subscriptions must not stop the hunt.
    if let Ok(Some(home)) = client.home_region()
        && home != client.region()
    {
        println!("{}", ui::yellow(&not_home_region(client.region(), &home)));
    }
    println!(
        "{}\n",
        ui::dim(&format!(
            "Pacing: every ~{} (±{:.0}%), at least {}; 429 / 5xx / network errors back off up to {}",
            ui::human(plan.interval),
            plan.jitter * 100.0,
            ui::human(plan.min_wait),
            ui::human(plan.max_backoff),
        ))
    );
    if allow_over_free {
        println!(
            "{}",
            ui::yellow(
                "ALLOW_OVER_FREE_LIMIT is on: sizes above the Always Free allowance may be billed."
            )
        );
    }

    preflight(&client, &plan, allow_over_free)?;

    match catcher::run(&client, &plan, &mut Console::new()) {
        Ok(instance) => {
            let console = format!(
                "https://cloud.oracle.com/compute/instances/{}?region={}",
                instance.id,
                client.region()
            );
            println!(
                "\n{}",
                ui::green(&format!("✓ SUCCESS! Instance created: {}", instance.id))
            );
            if let Some(state) = &instance.lifecycle_state {
                println!("State: {state}");
            }
            println!("Console: {console}");
            println!(
                "The public IP shows up on that page once the state is RUNNING (a minute or two)."
            );
            notify::send(
                telegram.as_ref(),
                &format!(
                    "✅ OCI A1 instance created ({}, {}).\n{console}",
                    plan.details.display_name,
                    client.region()
                ),
            );
            Ok(())
        }
        Err(error) => {
            let message = describe_failure(&error);
            notify::send(
                telegram.as_ref(),
                &format!("⛔ oci-arm-catcher stopped:\n{message}"),
            );
            Err(anyhow::anyhow!(message))
        }
    }
}

/// Before the first launch: is there already an A1 instance (maybe from an earlier run), and
/// would another one leave the Always Free allowance? Needs permission to list instances; if
/// that is missing, say so and carry on — OCI still enforces its own limits.
fn preflight(client: &Client, plan: &catcher::Plan, allow_over_free: bool) -> Result<()> {
    let d = &plan.details;
    let request = settings::request(
        d.shape_config.ocpus,
        d.shape_config.memory_in_gbs,
        d.source_details.boot_volume_size_in_gbs,
    );
    match client.instances(&d.compartment_id) {
        Ok(instances) => {
            let existing = guard::live_a1(&instances).len();
            guard::check_existing(&instances, &request, &d.display_name, allow_over_free)
                .map_err(|reason| anyhow::anyhow!("{reason}\nNothing was launched."))?;
            println!(
                "{}",
                ui::dim(&format!(
                    "Pre-flight OK: {existing} A1 instance(s) in this compartment, room for the new one."
                ))
            );
        }
        Err(error) => println!(
            "{}",
            ui::yellow(&format!(
                "warning: could not list instances ({error}); skipping the duplicate check. \
                 OCI still enforces its own limits."
            ))
        ),
    }
    Ok(())
}

/// The error text plus a hint and the request id Oracle support asks for.
fn describe_failure(error: &Error) -> String {
    let mut message = error.to_string();
    if let Some(hint) = hint_for(error) {
        message.push_str(&format!("\n\nhint: {hint}"));
    }
    if let Error::Api(api) = error
        && let Some(id) = &api.request_id
    {
        message.push_str(&format!("\nopc-request-id: {id}"));
    }
    message
}

/// A next step for the errors people actually hit.
fn hint_for(error: &Error) -> Option<&'static str> {
    if let Error::Transport(message) = error
        && catcher::is_unreadable_answer(message)
    {
        return Some(
            "OCI answered, but the reply could not be read, so an instance may have been \
             created. Look in the console (Compute -> Instances) before starting again.",
        );
    }
    let Error::Api(api) = error else {
        return None;
    };
    Some(match (api.status, api.code.as_str()) {
        (_, "LimitExceeded") => {
            "You are over your A1 allowance (Always Free: 2 OCPU / 12 GB in total). \
             Lower OCPUS / MEMORY_GB or remove existing A1 instances."
        }
        (401, _) => {
            "Authentication failed. Make sure the fingerprint matches the API key uploaded in \
             the console, that `region` is a region your tenancy is subscribed to (normally \
             your home region), and that this machine's clock is correct (OCI rejects \
             requests signed with a clock that is off by more than a few minutes)."
        }
        (404, _) => {
            "An OCID was not found or you lack access. Check that COMPARTMENT_ID, SUBNET_ID and \
             IMAGE_ID are from the same region as your credentials."
        }
        _ => return None,
    })
}

fn check(common: &CommonArgs, env_file: &EnvFile) -> Result<()> {
    let client = client(common, env_file)?;
    let ads = client
        .availability_domains()
        .map_err(|error| match &error {
            Error::Api(api) if api.status == 401 => {
                anyhow::anyhow!("{error}\n\nhint: {}", hint_for(&error).unwrap_or_default())
            }
            _ => anyhow::Error::from(error).context("signed request to OCI failed"),
        })?;
    println!(
        "OK: authenticated to {} as tenancy {}",
        client.region(),
        client.tenancy()
    );
    println!("  credentials: {}", credential_source(common, env_file));
    match client.home_region().ok().flatten() {
        Some(home) if home == client.region() => {
            println!("  home region: {home} (Always Free applies here)")
        }
        Some(home) => println!("{}", ui::yellow(&not_home_region(client.region(), &home))),
        None => {}
    }
    for ad in ads {
        println!("  availability domain: {}", ad.name);
    }
    Ok(())
}

/// Always Free instances can only be created in the tenancy's home region.
fn not_home_region(region: &str, home: &str) -> String {
    format!(
        "warning: {region} is not your home region ({home}). Always Free instances can only be \
         created in the home region; set OCI_REGION / region={home}."
    )
}

fn discover(args: &DiscoverArgs, common: &CommonArgs, env_file: &EnvFile) -> Result<()> {
    let client = client(common, env_file)?;
    let compartment = args
        .compartment_id
        .clone()
        .or_else(|| env_file.get("COMPARTMENT_ID").cloned())
        .unwrap_or_else(|| client.tenancy().to_owned());

    println!(
        "# Region: {} — paste what you need into .env\n",
        client.region()
    );
    println!("COMPARTMENT_ID=\"{compartment}\"");

    let ads = client.availability_domains()?;
    let names: Vec<_> = ads.iter().map(|ad| ad.name.as_str()).collect();
    if names.len() > 1 {
        println!("AVAILABILITY_DOMAINS=\"{}\"", names.join(","));
    } else if let Some(ad) = names.first() {
        println!("AVAILABILITY_DOMAIN=\"{ad}\"");
    }

    let subnets = client.subnets(&compartment)?;
    let public: Vec<_> = subnets
        .iter()
        .filter(|s| s.prohibit_public_ip_on_vnic != Some(true))
        .collect();
    match public.as_slice() {
        [] => println!(
            "# No public subnet in this compartment. Create a VCN with the console's \
             \"VCN Wizard\" (Internet connectivity), then run discover again."
        ),
        [only] => println!("SUBNET_ID=\"{}\"", only.id),
        many => {
            println!("# Public subnets (pick one):");
            for (i, s) in many.iter().enumerate() {
                let line = format!("SUBNET_ID=\"{}\"", s.id);
                let name = s.display_name.as_deref().unwrap_or("");
                let cidr = s.cidr_block.as_deref().unwrap_or("");
                if i == 0 {
                    println!("{line}  # {name} {cidr}");
                } else {
                    println!("# {line}  # {name} {cidr}");
                }
            }
        }
    }

    let images = client.a1_images(&compartment, &args.os)?;
    let ranked = rank_images(&images, args.os_version.as_deref());
    match ranked.split_first() {
        Some((best, rest)) => {
            println!(
                "IMAGE_ID=\"{}\"  # {}",
                best.id,
                best.display_name.as_deref().unwrap_or(&args.os)
            );
            for image in rest.iter().take(3) {
                println!(
                    "# IMAGE_ID=\"{}\"  # {}",
                    image.id,
                    image.display_name.as_deref().unwrap_or(&args.os)
                );
            }
        }
        None => println!(
            "# No A1 image found for \"{}\"; try --os \"Oracle Linux\"",
            args.os
        ),
    }

    for key in ["id_ed25519.pub", "id_rsa.pub"] {
        let path = oci_arm_catcher_core::expand_home(&format!("~/.ssh/{key}"));
        if path.is_file() {
            // $HOME keeps the line portable; .env parsing expands it.
            println!("SSH_KEY_FILE=\"$HOME/.ssh/{key}\"");
            break;
        }
    }
    println!("OCPUS=2\nMEMORY_GB=12\nBOOT_VOLUME_GB=140");
    Ok(())
}

/// Images worth booting, best first: highest OS version, then newest. Minimal and GPU builds
/// are left out, and `os_version` (e.g. `24.04`) narrows the list when given.
fn rank_images<'a>(
    images: &'a [oci_arm_catcher_core::api::Image],
    os_version: Option<&str>,
) -> Vec<&'a oci_arm_catcher_core::api::Image> {
    fn version(image: &oci_arm_catcher_core::api::Image) -> (u32, u32) {
        let text = image.operating_system_version.as_deref().unwrap_or("");
        let mut parts = text.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
    }
    let mut usable: Vec<_> = images
        .iter()
        .filter(|image| {
            let name = image.display_name.as_deref().unwrap_or("").to_lowercase();
            !name.contains("minimal") && !name.contains("gpu")
        })
        .filter(|image| {
            os_version
                .is_none_or(|wanted| image.operating_system_version.as_deref() == Some(wanted))
        })
        .collect();
    // Stable sort keeps "newest first" from the API within the same version.
    usable.sort_by_key(|image| std::cmp::Reverse(version(image)));
    usable
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_arm_catcher_core::api::Image;

    fn image(id: &str, name: &str, version: &str) -> Image {
        Image {
            id: id.into(),
            display_name: Some(name.into()),
            operating_system_version: Some(version.into()),
        }
    }

    #[test]
    fn picks_the_newest_full_ubuntu_not_a_minimal_one() {
        let images = [
            image(
                "min",
                "Canonical-Ubuntu-24.04-Minimal-aarch64-2026.10.01-0",
                "24.04",
            ),
            image("a", "Canonical-Ubuntu-24.04-aarch64-2026.10.01-0", "24.04"),
            image(
                "old",
                "Canonical-Ubuntu-22.04-aarch64-2026.10.05-0",
                "22.04",
            ),
            image("b", "Canonical-Ubuntu-24.04-aarch64-2026.09.01-0", "24.04"),
        ];
        let ranked = rank_images(&images, None);
        let ids: Vec<_> = ranked.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "old"]);
        let only_22: Vec<_> = rank_images(&images, Some("22.04"))
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(only_22, ["old"]);
    }

    #[test]
    fn explains_an_unreadable_success_answer() {
        let error = Error::Transport("unexpected response from iaas: eof".into());
        assert!(describe_failure(&error).contains("may have been created"));
    }
}
