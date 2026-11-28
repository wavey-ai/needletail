use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use needletail::operations_entrypoint::OperationsEntrypointPolicy;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const ASSIGNMENT_FILE: &str = "/run/needletail/operations-collector.json";
const CONFIG_KEYS: [&str; 9] = [
    "NEEDLETAIL_OPS_LISTEN",
    "NEEDLETAIL_OPS_ASSIGNMENT_FILE",
    "NEEDLETAIL_OPS_AUTHORITY",
    "NEEDLETAIL_OPS_ENTRYPOINT_HOST",
    "NEEDLETAIL_OPS_ALLOWED_ENDPOINTS",
    "NEEDLETAIL_OPS_LEASE_SAFETY_MARGIN_MS",
    "NEEDLETAIL_OPS_MAX_CLOCK_SKEW_MS",
    "NEEDLETAIL_OPS_MAX_LEASE_DURATION_MS",
    "NEEDLETAIL_OPS_MAX_CONNECTIONS",
];

#[derive(Parser)]
#[command(about = "Validate or install the Needletail Operations discovery service")]
struct Args {
    #[arg(long, value_name = "CONFIG", conflicts_with_all = ["binary", "config"])]
    check: Option<PathBuf>,

    #[arg(value_name = "BINARY", required_unless_present = "check")]
    binary: Option<PathBuf>,

    #[arg(value_name = "CONFIG", required_unless_present = "check")]
    config: Option<PathBuf>,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("operations entry point: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn run(args: Args) -> Result<()> {
    if let Some(config) = args.check {
        read_config(&config)?;
        println!("operations entry point configuration is valid");
        return Ok(());
    }
    let (Some(binary), Some(config)) = (args.binary, args.config) else {
        bail!("installation requires a binary and a configuration file");
    };
    install(&binary, &config)
}

fn read_config(path: &Path) -> Result<String> {
    ensure!(
        path.is_file(),
        "configuration file is missing: {}",
        path.display()
    );
    let config = fs::read_to_string(path)
        .with_context(|| format!("read configuration {}", path.display()))?;
    validate_config(&config).with_context(|| format!("configuration {}", path.display()))?;
    Ok(config)
}

fn validate_config(config: &str) -> Result<()> {
    let mut settings = BTreeMap::new();
    for (index, line) in config.split_terminator('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line_number = index + 1;
        let (key, value) = line
            .split_once('=')
            .filter(|(_, value)| {
                !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control())
            })
            .with_context(|| format!("line {line_number}: expected an unquoted KEY=value entry"))?;
        ensure!(
            CONFIG_KEYS.contains(&key),
            "line {line_number}: unsupported setting {key}"
        );
        ensure!(
            settings.insert(key, value).is_none(),
            "line {line_number}: duplicate {key}"
        );
    }
    let setting = |key| {
        settings
            .get(key)
            .copied()
            .with_context(|| format!("{key} is required"))
    };
    let [listen, assignment, authority, host, endpoints, margin, skew, max_lease, max_connections] =
        CONFIG_KEYS;

    let listen_value = setting(listen)?;
    let listen_port = listen_value
        .strip_prefix("127.0.0.1:")
        .or_else(|| listen_value.strip_prefix("[::1]:"))
        .context("NEEDLETAIL_OPS_LISTEN must be a loopback address")?;
    validate_port(listen_port).context("NEEDLETAIL_OPS_LISTEN")?;
    ensure!(
        setting(assignment)? == ASSIGNMENT_FILE,
        "assignment file must be {ASSIGNMENT_FILE}"
    );

    let authority = setting(authority)?;
    let host = setting(host)?;
    let endpoints = setting(endpoints)?;
    let margin = decimal(setting(margin)?).context(margin)?;
    let skew = decimal(setting(skew)?).context(skew)?;
    let max_lease = decimal(setting(max_lease)?).context(max_lease)?;
    let max_connections =
        usize::try_from(decimal(setting(max_connections)?).context(max_connections)?)
            .context("connection limit is out of range")?;
    ensure!(max_connections > 0, "maximum connections must be positive");

    OperationsEntrypointPolicy::new(
        authority.to_owned(),
        host.to_owned(),
        endpoints.split(',').map(str::to_owned).collect(),
        margin,
        skew,
        max_lease,
    )
    .context("invalid Operations entry point policy")?;
    ensure!(
        !placeholder_hostname(host),
        "replace the placeholder entry point host"
    );
    for endpoint in endpoints.split(',') {
        let authority = endpoint
            .strip_prefix("https://")
            .and_then(|value| value.strip_suffix("/mesh"))
            .context("invalid allowed endpoint")?;
        let endpoint_host = if let Some((endpoint_host, port)) = authority.split_once(':') {
            validate_port(port).context("invalid allowed endpoint port")?;
            endpoint_host
        } else {
            authority
        };
        ensure!(
            !placeholder_hostname(endpoint_host),
            "replace placeholder endpoint {endpoint}"
        );
        ensure!(
            !endpoint_host.eq_ignore_ascii_case(host),
            "an allowed endpoint redirects to the global host"
        );
    }
    Ok(())
}

fn placeholder_hostname(host: &str) -> bool {
    const RESERVED: [&str; 7] = [
        "example",
        "invalid",
        "localhost",
        "test",
        "example.com",
        "example.net",
        "example.org",
    ];
    let host = host.to_ascii_lowercase();
    RESERVED.iter().any(|&reserved| {
        host == reserved
            || host
                .strip_suffix(reserved)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn decimal(value: &str) -> Result<u64> {
    ensure!(
        !value.is_empty()
            && value.len() <= 18
            && value.bytes().all(|byte| byte.is_ascii_digit())
            && (value == "0" || !value.starts_with('0')),
        "expected a decimal integer"
    );
    Ok(value.parse()?)
}

fn validate_port(value: &str) -> Result<()> {
    ensure!(
        value.len() <= 5 && u16::try_from(decimal(value)?).is_ok_and(|port| port > 0),
        "port is out of range"
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install(_binary: &Path, _config: &Path) -> Result<()> {
    bail!("installation requires Linux with systemd");
}

#[cfg(target_os = "linux")]
fn install(binary: &Path, config: &Path) -> Result<()> {
    linux::install(binary, config)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs::{File, OpenOptions, Permissions};
    use std::io::{self, Read};
    use std::os::unix::fs::{fchown, DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::process::{self, Command};
    use std::time::{SystemTime, UNIX_EPOCH};

    const SERVICE: &str = "needletail-operations-entrypoint.service";
    const UNIT: &[u8] = include_bytes!("../../deploy/needletail-operations-entrypoint.service");
    const TMPFILES: &[u8] = include_bytes!("../../deploy/needletail-operations.tmpfiles");
    const TMPFILES_TARGET: &str = "/etc/tmpfiles.d/needletail-operations.conf";

    pub(super) fn install(binary: &Path, config: &Path) -> Result<()> {
        let id = system_command("id")
            .arg("-u")
            .output()
            .context("read effective user ID")?;
        ensure!(
            id.status.success() && id.stdout == b"0\n",
            "installation must run as root"
        );
        let metadata =
            fs::metadata(binary).with_context(|| format!("inspect {}", binary.display()))?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "binary is not an executable file: {}",
            binary.display()
        );
        let mut binary = File::open(binary).context("open Operations executable")?;
        let config = read_config(config)?;

        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open("/run/needletail-operations-install.lock")
            .context("open the installer lock")?;
        lock.lock().context("lock the Operations installation")?;

        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create("/etc/needletail")
            .context("create /etc/needletail")?;
        install_file(
            "/usr/local/bin/needletail-ops-entrypoint",
            0o755,
            &mut binary,
        )?;
        install_file(
            "/etc/needletail/operations-entrypoint.env",
            0o640,
            config.as_bytes(),
        )?;
        install_file(
            "/etc/systemd/system/needletail-operations-entrypoint.service",
            0o644,
            UNIT,
        )?;
        install_file(TMPFILES_TARGET, 0o644, TMPFILES)?;

        run_system("systemd-tmpfiles", &["--create", TMPFILES_TARGET])?;
        run_system("systemctl", &["daemon-reload"])?;
        run_system("systemctl", &["enable", SERVICE])?;
        run_system("systemctl", &["restart", SERVICE])?;
        run_system("systemctl", &["is-active", "--quiet", SERVICE])?;

        println!("installed needletail-operations-entrypoint");
        println!("readiness remains 503 until the durable controller publishes a safe assignment");
        Ok(())
    }

    fn install_file(destination: &str, mode: u32, mut input: impl Read) -> Result<()> {
        let target = Path::new(destination);
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let temporary = target.with_extension(format!("install-{}-{nonce}", process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .with_context(|| format!("stage {destination}"))?;
        let result = (|| -> io::Result<()> {
            io::copy(&mut input, &mut file)?;
            fchown(&file, Some(0), Some(0))?;
            file.set_permissions(Permissions::from_mode(mode))?;
            file.sync_all()?;
            fs::rename(&temporary, target)?;
            if let Some(parent) = target.parent() {
                File::open(parent)?.sync_all()?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result.with_context(|| format!("install {destination}"))
    }

    fn system_command(program: &str) -> Command {
        let mut command = Command::new(program);
        command.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
        command
    }

    fn run_system(program: &str, args: &[&str]) -> Result<()> {
        let status = system_command(program)
            .args(args)
            .status()
            .with_context(|| format!("run {program} {}", args.join(" ")))?;
        ensure!(
            status.success(),
            "{program} {} failed with {status}",
            args.join(" ")
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "\
NEEDLETAIL_OPS_LISTEN=127.0.0.1:19449
NEEDLETAIL_OPS_ASSIGNMENT_FILE=/run/needletail/operations-collector.json
NEEDLETAIL_OPS_AUTHORITY=needletail-controller
NEEDLETAIL_OPS_ENTRYPOINT_HOST=ops.needletail.internal
NEEDLETAIL_OPS_ALLOWED_ENDPOINTS=https://ops-eu.needletail.internal/mesh,https://ops-us.needletail.internal:8443/mesh
NEEDLETAIL_OPS_LEASE_SAFETY_MARGIN_MS=5000
NEEDLETAIL_OPS_MAX_CLOCK_SKEW_MS=1000
NEEDLETAIL_OPS_MAX_LEASE_DURATION_MS=30000
NEEDLETAIL_OPS_MAX_CONNECTIONS=128
";

    #[test]
    fn accepts_loopback_addresses_and_crlf_policy_files() {
        validate_config(VALID).unwrap();
        validate_config(&VALID.replace("127.0.0.1", "[::1]").replace('\n', "\r\n")).unwrap();
    }

    #[test]
    fn rejects_invalid_install_settings() {
        for (valid, invalid) in [
            ("127.0.0.1:19449", "0.0.0.0:19449"),
            ("127.0.0.1:19449", "127.0.0.1:019449"),
            (ASSIGNMENT_FILE, "/tmp/operations-collector.json"),
            ("ops.needletail.internal", "OPS.Example.com"),
            ("ops-eu.needletail.internal", "ops-eu.invalid"),
            (
                "ops-us.needletail.internal:8443",
                "OPS.NEEDLETAIL.INTERNAL:8443",
            ),
            (
                "ops-us.needletail.internal:8443",
                "ops-us.needletail.internal:08443",
            ),
            ("=5000", "=999"),
            ("=30000", "=0"),
            ("=128", "=0"),
            ("NEEDLETAIL_OPS_MAX_CONNECTIONS=128\n", ""),
        ] {
            assert!(
                validate_config(&VALID.replace(valid, invalid)).is_err(),
                "accepted {invalid:?} in place of {valid:?}"
            );
        }
        assert!(validate_config(&format!("{VALID}NEEDLETAIL_OPS_AUTHORITY=other\n")).is_err());
    }
}
