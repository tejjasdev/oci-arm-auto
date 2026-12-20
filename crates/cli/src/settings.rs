//! Turning flags, environment and the `.env` file into a launch plan.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use oci_arm_catcher_core::api::{A1_FLEX, ShapeConfig, SourceDetails, VnicDetails};
use oci_arm_catcher_core::catcher::{DEFAULT_INTERVAL, DEFAULT_JITTER, MAX_BACKOFF, MIN_INTERVAL};
use oci_arm_catcher_core::guard::{self, FREE_MEMORY_GB, FREE_OCPUS};
use oci_arm_catcher_core::{LaunchDetails, Plan, Profile, expand_home};

use crate::args::{CommonArgs, LaunchArgs};
use crate::exit::UsageError;

/// Boot volume when none is set: 140 GB of the 200 GB Always Free storage.
const DEFAULT_BOOT_VOLUME_GB: u64 = 140;

/// `KEY=value` pairs from a `.env` file.
pub type EnvFile = HashMap<String, String>;

/// Read the settings file: the one named, else `./.env` if there is one, else nothing.
pub fn load_env_file(common: &CommonArgs) -> Result<(Option<PathBuf>, EnvFile)> {
    let path = match &common.env_file {
        Some(path) => {
            if !path.is_file() {
                bail!(UsageError::new(format!(
                    "settings file not found: {}",
                    path.display()
                )));
            }
            path.clone()
        }
        None => {
            let default = PathBuf::from(".env");
            if !default.is_file() {
                return Ok((None, EnvFile::new()));
            }
            default
        }
    };
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok((Some(path), parse_env(&text)))
}

/// Parse `KEY=value` lines the way the shell scripts read them: `#` comments, optional
/// `export`, optional quotes, and `$HOME` / `${HOME}` / `%USERPROFILE%` expanded.
pub fn parse_env(text: &str) -> EnvFile {
    let home = dirs_home();
    let mut vars = EnvFile::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let value = env_value(value);
        let value = value
            .replace("${HOME}", &home)
            .replace("$HOME", &home)
            .replace("%USERPROFILE%", &home);
        vars.insert(key.to_owned(), value);
    }
    vars
}

/// The value part of a line: quoted up to the closing quote, otherwise up to a ` #` comment.
/// `discover` writes `IMAGE_ID="ocid1..."  # Oracle Linux ...`, so both forms carry comments.
fn env_value(raw: &str) -> &str {
    let raw = raw.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = raw.strip_prefix(quote)
            && let Some(end) = rest.find(quote)
        {
            return &rest[..end];
        }
    }
    let end = raw
        .char_indices()
        .find(|&(i, c)| c == '#' && (i == 0 || raw[..i].ends_with(char::is_whitespace)))
        .map_or(raw.len(), |(i, _)| i);
    raw[..end].trim_end()
}

fn dirs_home() -> String {
    expand_home("~").to_string_lossy().into_owned()
}

/// A flag/env value, else the `.env` value, parsed.
fn pick<T: std::str::FromStr>(flag: Option<T>, file: &EnvFile, key: &str) -> Result<Option<T>>
where
    T::Err: std::fmt::Display,
{
    if flag.is_some() {
        return Ok(flag);
    }
    match file.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(raw) => raw
            .parse()
            .map(Some)
            .map_err(|e| UsageError::new(format!("{key}={raw:?}: {e}")).into()),
    }
}

/// A setting that has no command-line flag: the process environment first, then `.env`.
pub fn setting(file: &EnvFile, key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            file.get(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        })
}

/// `ALLOW_OVER_FREE_LIMIT=1`: for pay-as-you-go accounts that knowingly want more than the
/// Always Free allowance. Off by default.
pub fn allow_over_free(file: &EnvFile) -> bool {
    setting(file, "ALLOW_OVER_FREE_LIMIT")
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Where Telegram messages go.
#[derive(Debug, Clone)]
pub struct Telegram {
    pub bot_token: String,
    pub chat_id: String,
}

/// Optional Telegram notifications: both `TELEGRAM_BOT_TOKEN` and `TELEGRAM_CHAT_ID`, or neither.
pub fn telegram(file: &EnvFile) -> Result<Option<Telegram>> {
    match (
        setting(file, "TELEGRAM_BOT_TOKEN"),
        setting(file, "TELEGRAM_CHAT_ID"),
    ) {
        (Some(bot_token), Some(chat_id)) => Ok(Some(Telegram { bot_token, chat_id })),
        (None, None) => Ok(None),
        _ => bail!(UsageError::new(
            "set both TELEGRAM_BOT_TOKEN and TELEGRAM_CHAT_ID, or neither"
        )),
    }
}

/// API credentials from the environment / `.env` instead of `~/.oci/config`.
///
/// Returns `None` when none of the `OCI_*` credential settings is present, so the OCI config
/// file is used. Setting only some of them is an error: a half-filled login should not silently
/// fall back to a different account.
pub fn profile_from_env(file: &EnvFile) -> Result<Option<Profile>> {
    let get = |key: &str| setting(file, key);
    let user = get("OCI_USER");
    let tenancy = get("OCI_TENANCY");
    let fingerprint = get("OCI_FINGERPRINT");
    let region = get("OCI_REGION");
    let key_file = get("OCI_KEY_FILE");
    if [&user, &tenancy, &fingerprint, &region, &key_file]
        .iter()
        .all(|v| v.is_none())
    {
        return Ok(None);
    }
    let mut missing = Vec::new();
    for (name, set) in [
        ("OCI_USER", user.is_some()),
        ("OCI_TENANCY", tenancy.is_some()),
        ("OCI_FINGERPRINT", fingerprint.is_some()),
        ("OCI_REGION", region.is_some()),
        ("OCI_KEY_FILE", key_file.is_some()),
    ] {
        if !set {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        bail!(UsageError::new(format!(
            "incomplete API credentials in the environment / .env, missing: {}\n\
             Set all five (OCI_USER, OCI_TENANCY, OCI_FINGERPRINT, OCI_REGION, OCI_KEY_FILE) \
             or none of them to use ~/.oci/config.",
            missing.join(", ")
        )));
    }
    Ok(Some(Profile {
        user: user.unwrap_or_default(),
        fingerprint: fingerprint.unwrap_or_default(),
        tenancy: tenancy.unwrap_or_default(),
        region: region.unwrap_or_default(),
        key_file: expand_home(&key_file.unwrap_or_default()),
        pass_phrase: get("OCI_KEY_PASSPHRASE"),
    }))
}

/// Warn (not fail) when the private key can be read by other users on this machine.
#[cfg(unix)]
pub fn key_permission_warning(path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path).ok()?.permissions().mode();
    (mode & 0o077 != 0).then(|| {
        format!(
            "warning: {} is readable by other users (mode {:o}). Run: chmod 600 {}",
            path.display(),
            mode & 0o777,
            path.display()
        )
    })
}

#[cfg(not(unix))]
pub fn key_permission_warning(_path: &Path) -> Option<String> {
    None
}

/// Build the launch plan, reporting every missing setting at once.
pub fn plan(args: &LaunchArgs, file: &EnvFile) -> Result<Plan> {
    let compartment_id = pick(args.compartment_id.clone(), file, "COMPARTMENT_ID")?;
    // The scripts accept a single AVAILABILITY_DOMAIN or a rotating AVAILABILITY_DOMAINS list;
    // the list wins when both are set.
    let ads = pick(
        args.availability_domains.clone(),
        file,
        "AVAILABILITY_DOMAINS",
    )?
    .or(pick(None::<String>, file, "AVAILABILITY_DOMAIN")?)
    .or_else(|| std::env::var("AVAILABILITY_DOMAIN").ok());
    let subnet_id = pick(args.subnet_id.clone(), file, "SUBNET_ID")?;
    let image_id = pick(args.image_id.clone(), file, "IMAGE_ID")?;
    let ssh_key_file = pick(args.ssh_key_file.clone(), file, "SSH_KEY_FILE")?;
    let ocpus = pick(args.ocpus, file, "OCPUS")?.unwrap_or(FREE_OCPUS);
    let memory_gb = pick(args.memory_gb, file, "MEMORY_GB")?.unwrap_or(FREE_MEMORY_GB);
    let display_name =
        pick(args.display_name.clone(), file, "DISPLAY_NAME")?.unwrap_or("arm-free-1".into());
    let boot_volume_gb =
        Some(pick(args.boot_volume_gb, file, "BOOT_VOLUME_GB")?.unwrap_or(DEFAULT_BOOT_VOLUME_GB));
    let interval = Duration::from_secs(
        pick(args.retry_interval, file, "RETRY_INTERVAL")?.unwrap_or(DEFAULT_INTERVAL.as_secs()),
    );
    let max_attempts = pick(args.max_attempts, file, "MAX_ATTEMPTS")?;

    let availability_domains: Vec<String> = ads
        .iter()
        .flat_map(|list| list.split(','))
        .map(str::trim)
        .filter(|ad| !ad.is_empty())
        .map(str::to_owned)
        .collect();

    let mut missing = Vec::new();
    for (name, set) in [
        ("COMPARTMENT_ID", compartment_id.is_some()),
        ("AVAILABILITY_DOMAIN(S)", !availability_domains.is_empty()),
        ("SUBNET_ID", subnet_id.is_some()),
        ("IMAGE_ID", image_id.is_some()),
        ("SSH_KEY_FILE", ssh_key_file.is_some()),
    ] {
        if !set {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        bail!(UsageError::new(format!(
            "missing settings: {}\n\
             Put them in .env (see .env.example) or pass them as flags; \
             `oci-arm-catcher discover` prints most of them.",
            missing.join(", ")
        )));
    }

    // The safety rails: a typo must not hammer the API, and a size above the Always Free
    // allowance must not reach OCI at all (it would bill on a pay-as-you-go account).
    if interval < MIN_INTERVAL {
        bail!(UsageError::new(format!(
            "RETRY_INTERVAL={}s is too short; the minimum is {}s. Faster polling gains little \
             and gets the account throttled.",
            interval.as_secs(),
            MIN_INTERVAL.as_secs()
        )));
    }
    if !allow_over_free(file) {
        guard::check_request(&request(ocpus, memory_gb, boot_volume_gb)).map_err(|problems| {
            UsageError::new(format!(
                "{problems}\nAlways Free allows 2 OCPU / 12 GB / 200 GB in total. \
                 Pay-as-you-go and want more on purpose? Set ALLOW_OVER_FREE_LIMIT=1."
            ))
        })?;
    }

    let ssh_key_file = expand_home(&ssh_key_file.unwrap_or_default());
    let ssh_key = read_public_key(&ssh_key_file)?;

    Ok(Plan {
        details: LaunchDetails {
            availability_domain: String::new(),
            compartment_id: compartment_id.unwrap_or_default(),
            display_name,
            shape: A1_FLEX.to_owned(),
            shape_config: ShapeConfig {
                ocpus,
                memory_in_gbs: memory_gb,
            },
            source_details: SourceDetails {
                source_type: "image".to_owned(),
                image_id: image_id.unwrap_or_default(),
                boot_volume_size_in_gbs: boot_volume_gb,
            },
            create_vnic_details: VnicDetails {
                subnet_id: subnet_id.unwrap_or_default(),
                assign_public_ip: true,
            },
            metadata: BTreeMap::from([("ssh_authorized_keys".to_owned(), ssh_key)]),
        },
        availability_domains,
        interval,
        jitter: DEFAULT_JITTER,
        max_backoff: MAX_BACKOFF,
        min_wait: MIN_INTERVAL,
        max_attempts,
    })
}

/// The size part of a plan, as the guard wants it.
pub fn request(ocpus: f32, memory_gb: f32, boot_volume_gb: Option<u64>) -> guard::Request {
    guard::Request {
        ocpus,
        memory_gb,
        boot_volume_gb,
    }
}

/// The public key to put on the instance, refusing a private key by mistake.
fn read_public_key(path: &Path) -> Result<String> {
    let key = std::fs::read_to_string(path)
        .map_err(|e| UsageError::new(format!("SSH public key {}: {e}", path.display())))?;
    if key.contains("PRIVATE KEY") {
        bail!(UsageError::new(format!(
            "{} is a private key; SSH_KEY_FILE must be the .pub file",
            path.display()
        )));
    }
    Ok(key.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with_key(dir: &Path) -> EnvFile {
        let key = dir.join("id.pub");
        std::fs::write(&key, "ssh-ed25519 AAAA test\n").unwrap();
        parse_env(&format!(
            r#"
# comment
COMPARTMENT_ID="ocid1.tenancy.oc1..t"
AVAILABILITY_DOMAIN="Abcd:EU-AMSTERDAM-1-AD-1"
SUBNET_ID='ocid1.subnet.oc1..s'
IMAGE_ID=ocid1.image.oc1..i
export SSH_KEY_FILE="{}"
OCPUS=2
MEMORY_GB=12
"#,
            key.display()
        ))
    }

    #[test]
    fn parses_script_style_env_files() {
        let vars = parse_env("A=\"1\"\nB='two'\nexport C=3\n# D=4\nE=$HOME/x\nbad line\n");
        assert_eq!(vars["A"], "1");
        assert_eq!(vars["B"], "two");
        assert_eq!(vars["C"], "3");
        assert!(!vars.contains_key("D"));
        assert_eq!(vars["E"], format!("{}/x", dirs_home()));
    }

    #[test]
    fn trailing_comments_are_not_part_of_the_value() {
        // As `discover` prints it (issue #14).
        let vars = parse_env(concat!(
            "IMAGE_ID=\"ocid1.image.oc1..i\"  # Oracle-Linux-9-aarch64\n",
            "SUBNET_ID='ocid1.subnet.oc1..s' # public\n",
            "OCPUS=2 # cores\n",
            "TAG=a#b\n",
            "EMPTY= # nothing\n",
            "HASH=\"x # y\"\n",
        ));
        assert_eq!(vars["IMAGE_ID"], "ocid1.image.oc1..i");
        assert_eq!(vars["SUBNET_ID"], "ocid1.subnet.oc1..s");
        assert_eq!(vars["OCPUS"], "2");
        assert_eq!(vars["TAG"], "a#b");
        assert_eq!(vars["EMPTY"], "");
        assert_eq!(vars["HASH"], "x # y");
    }

    #[test]
    fn builds_a_plan_from_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(&LaunchArgs::default(), &env_with_key(dir.path())).unwrap();
        assert_eq!(plan.availability_domains, ["Abcd:EU-AMSTERDAM-1-AD-1"]);
        assert_eq!(plan.details.shape_config.ocpus, 2.0);
        assert_eq!(plan.details.display_name, "arm-free-1");
        assert_eq!(
            plan.details.metadata["ssh_authorized_keys"],
            "ssh-ed25519 AAAA test"
        );
        assert_eq!(plan.interval, Duration::from_secs(180));
        assert_eq!(plan.min_wait, MIN_INTERVAL);
        assert_eq!(
            plan.details.source_details.boot_volume_size_in_gbs,
            Some(140)
        );
    }

    #[test]
    fn size_defaults_to_the_free_allowance() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = env_with_key(dir.path());
        file.remove("OCPUS");
        file.remove("MEMORY_GB");
        let plan = plan(&LaunchArgs::default(), &file).unwrap();
        assert_eq!(plan.details.shape_config.ocpus, 2.0);
        assert_eq!(plan.details.shape_config.memory_in_gbs, 12.0);
    }

    #[test]
    fn too_short_an_interval_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for seconds in ["5", "59", "0"] {
            let mut file = env_with_key(dir.path());
            file.insert("RETRY_INTERVAL".into(), seconds.into());
            let err = plan(&LaunchArgs::default(), &file).unwrap_err();
            assert!(err.to_string().contains("too short"), "{seconds}: {err}");
        }
        let mut file = env_with_key(dir.path());
        file.insert("RETRY_INTERVAL".into(), "60".into());
        assert!(plan(&LaunchArgs::default(), &file).is_ok());
    }

    #[test]
    fn sizes_above_the_free_allowance_are_refused_unless_overridden() {
        let dir = tempfile::tempdir().unwrap();
        for (key, value) in [
            ("OCPUS", "4"),
            ("MEMORY_GB", "24"),
            ("BOOT_VOLUME_GB", "250"),
        ] {
            let mut file = env_with_key(dir.path());
            file.insert(key.into(), value.into());
            let err = plan(&LaunchArgs::default(), &file).unwrap_err();
            assert!(err.to_string().contains(key), "{key}: {err}");
            assert!(err.downcast_ref::<UsageError>().is_some());

            file.insert("ALLOW_OVER_FREE_LIMIT".into(), "1".into());
            assert!(
                plan(&LaunchArgs::default(), &file).is_ok(),
                "{key} override"
            );
        }
    }

    #[test]
    fn credentials_come_from_env_or_not_at_all() {
        assert!(profile_from_env(&EnvFile::new()).unwrap().is_none());

        let file = parse_env(
            "OCI_USER=ocid1.user.oc1..u\nOCI_TENANCY=ocid1.tenancy.oc1..t\n\
             OCI_FINGERPRINT=aa:bb\nOCI_REGION=ap-mumbai-1\nOCI_KEY_FILE=\"$HOME/.oci/key.pem\"\n",
        );
        let profile = profile_from_env(&file).unwrap().unwrap();
        assert_eq!(profile.region, "ap-mumbai-1");
        assert_eq!(
            profile.key_file,
            PathBuf::from(dirs_home()).join(".oci/key.pem")
        );
        assert_eq!(profile.pass_phrase, None);

        // Half a login must not fall back silently.
        let half = parse_env("OCI_USER=ocid1.user.oc1..u\nOCI_REGION=ap-mumbai-1\n");
        let err = profile_from_env(&half).unwrap_err().to_string();
        let missing = err.lines().next().unwrap();
        for key in ["OCI_TENANCY", "OCI_FINGERPRINT", "OCI_KEY_FILE"] {
            assert!(missing.contains(key), "{err}");
        }
        assert!(!missing.contains("OCI_USER"), "{err}");
        assert!(!missing.contains("OCI_REGION"), "{err}");
    }

    #[test]
    fn telegram_needs_both_settings() {
        assert!(telegram(&EnvFile::new()).unwrap().is_none());
        let both = parse_env("TELEGRAM_BOT_TOKEN=123:abc\nTELEGRAM_CHAT_ID=42\n");
        assert_eq!(telegram(&both).unwrap().unwrap().chat_id, "42");
        let one = parse_env("TELEGRAM_BOT_TOKEN=123:abc\n");
        assert!(telegram(&one).is_err());
    }

    #[test]
    fn flags_override_file_and_ad_list_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = env_with_key(dir.path());
        file.insert("AVAILABILITY_DOMAINS".into(), "AD-1, AD-2,".into());
        file.insert("BOOT_VOLUME_GB".into(), "100".into());
        let args = LaunchArgs {
            ocpus: Some(1.0),
            memory_gb: Some(6.0),
            ..LaunchArgs::default()
        };
        let plan = plan(&args, &file).unwrap();
        assert_eq!(plan.details.shape_config.ocpus, 1.0);
        assert_eq!(plan.availability_domains, ["AD-1", "AD-2"]);
        assert_eq!(
            plan.details.source_details.boot_volume_size_in_gbs,
            Some(100)
        );
    }

    #[test]
    fn reports_all_missing_settings() {
        let err = plan(&LaunchArgs::default(), &EnvFile::new()).unwrap_err();
        let msg = err.to_string();
        for key in ["COMPARTMENT_ID", "SUBNET_ID", "IMAGE_ID", "SSH_KEY_FILE"] {
            assert!(msg.contains(key), "{msg}");
        }
    }

    #[test]
    fn rejects_bad_numbers_and_private_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = env_with_key(dir.path());
        file.insert("OCPUS".into(), "two".into());
        assert!(
            plan(&LaunchArgs::default(), &file)
                .unwrap_err()
                .to_string()
                .contains("OCPUS")
        );

        let mut file = env_with_key(dir.path());
        let private = dir.path().join("id");
        std::fs::write(&private, "-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
        file.insert("SSH_KEY_FILE".into(), private.display().to_string());
        assert!(
            plan(&LaunchArgs::default(), &file)
                .unwrap_err()
                .to_string()
                .contains(".pub")
        );
    }
}
