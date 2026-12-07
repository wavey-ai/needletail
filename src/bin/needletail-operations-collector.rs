use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use needletail::operations_controller::{
    atomic_write_json, read_controller_state, OperationsControllerState,
    MAX_OPERATIONS_SNAPSHOT_BYTES,
};
use needletail::operations_snapshot::{
    assemble_operations_snapshot, snapshot_matches_controller, NodeSnapshot,
};
use reqwest::{Certificate, Client, Url};
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::time::{interval, timeout, MissedTickBehavior};

const SOURCE_CONFIG_SCHEMA: &str = "needletail.operations-sources.v1";
const MAX_SOURCE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_NODE_POLLS: usize = 64;

#[derive(Debug, Parser)]
#[command(
    name = "needletail-operations-collector",
    about = "Assemble or copy the single quorum-elected global Operations snapshot"
)]
struct Args {
    #[arg(long, env = "NEEDLETAIL_NODE_ID")]
    node_id: String,

    #[arg(long, env = "NEEDLETAIL_CONTROLLER_STATE_FILE")]
    controller_state_file: PathBuf,

    #[arg(long, env = "NEEDLETAIL_OPERATIONS_SNAPSHOT_FILE")]
    snapshot_file: PathBuf,

    #[arg(long, env = "NEEDLETAIL_OPERATIONS_SOURCES_FILE")]
    sources_file: PathBuf,

    #[arg(
        long,
        env = "NEEDLETAIL_TLS_CA_CERT",
        default_value = "/etc/needletail/tls/ca.pem"
    )]
    tls_ca_cert: PathBuf,

    #[arg(
        long,
        env = "NEEDLETAIL_OPERATIONS_POLL_INTERVAL_MS",
        default_value_t = 1_000
    )]
    poll_interval_ms: u64,

    #[arg(
        long,
        env = "NEEDLETAIL_OPERATIONS_REQUEST_TIMEOUT_MS",
        default_value_t = 2_500
    )]
    request_timeout_ms: u64,

    #[arg(
        long,
        env = "NEEDLETAIL_OPS_LEASE_SAFETY_MARGIN_MS",
        default_value_t = 5_000
    )]
    lease_safety_margin_ms: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationsSources {
    schema: String,
    stale_after_ms: u64,
    nodes: Vec<HttpSource>,
    contributor: Option<HttpSource>,
    contributor_node: Option<Value>,
    #[serde(default)]
    topology_links: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpSource {
    node_id: String,
    endpoint: String,
    address: SocketAddr,
}

struct PreparedSource {
    source: HttpSource,
    client: Client,
}

#[tokio::main]
async fn main() -> Result<()> {
    needletail::pqc_tls::install_pqc_crypto_provider();
    let args = Args::parse();
    if args.poll_interval_ms == 0 || args.request_timeout_ms == 0 {
        bail!("Operations poll and request timeouts must be positive");
    }
    let sources = read_sources(&args.sources_file)?;
    let tls_ca = Certificate::from_pem(
        &fs::read(&args.tls_ca_cert)
            .with_context(|| format!("failed to read {}", args.tls_ca_cert.display()))?,
    )
    .context("failed to decode the Operations source CA certificate")?;
    let prepared_nodes = sources
        .nodes
        .iter()
        .cloned()
        .map(|source| prepare_source_for_node(source, &args.node_id, &tls_ca))
        .collect::<Result<Vec<_>>>()?;
    let prepared_contributor = sources
        .contributor
        .clone()
        .map(|source| prepare_source(source, &tls_ca))
        .transpose()?;
    ensure_secure_parent(&args.snapshot_file)?;

    let mut cached_leader: Option<(String, SocketAddr, PreparedSource)> = None;
    let mut ticker = interval(Duration::from_millis(args.poll_interval_ms));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let now = now_unix_ms();
        let state_path = args.controller_state_file.clone();
        let controller_read =
            tokio::task::spawn_blocking(move || read_controller_state(&state_path)).await;
        let controller = match controller_read {
            Ok(Ok(controller)) if controller.lease_is_current(now, args.lease_safety_margin_ms) => {
                controller
            }
            Ok(Ok(_)) => {
                eprintln!("Operations collector is fenced: no current quorum lease");
                continue;
            }
            Ok(Err(error)) => {
                eprintln!("Operations collector state unavailable: {error}");
                continue;
            }
            Err(error) => {
                eprintln!("Operations controller state reader task failed: {error}");
                continue;
            }
        };
        let result = if controller.assignment.leader_node_id == args.node_id {
            cached_leader = None;
            assemble_leader_snapshot(
                &controller,
                &prepared_nodes,
                prepared_contributor.as_ref(),
                sources.contributor_node.as_ref(),
                &sources.topology_links,
                sources.stale_after_ms,
                args.request_timeout_ms,
            )
            .await
        } else {
            copy_leader_snapshot(
                &controller,
                sources.stale_after_ms,
                args.request_timeout_ms,
                &tls_ca,
                &mut cached_leader,
            )
            .await
        };
        match result {
            Ok(snapshot) => {
                let snapshot_file = args.snapshot_file.clone();
                match tokio::task::spawn_blocking(move || {
                    atomic_write_json(&snapshot_file, &snapshot, MAX_OPERATIONS_SNAPSHOT_BYTES)
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        eprintln!("failed to publish the Operations snapshot: {error}");
                    }
                    Err(error) => {
                        eprintln!("Operations snapshot writer task failed: {error}");
                    }
                }
            }
            Err(error) => eprintln!("Operations snapshot update failed: {error:#}"),
        }
    }
}

fn read_sources(path: &Path) -> Result<OperationsSources> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read Operations sources {}", path.display()))?;
    if bytes.len() > 1024 * 1024 {
        bail!("Operations sources file exceeds 1 MiB");
    }
    let sources: OperationsSources =
        serde_json::from_slice(&bytes).context("failed to decode Operations sources")?;
    if sources.schema != SOURCE_CONFIG_SCHEMA {
        bail!("unsupported Operations sources schema");
    }
    if sources.nodes.len() < 3 || sources.nodes.len() > 1024 {
        bail!("Operations sources must contain between 3 and 1024 mesh nodes");
    }
    if sources.stale_after_ms == 0 || sources.stale_after_ms > 60_000 {
        bail!("Operations source freshness must be between 1 and 60000 ms");
    }
    let mut identities = std::collections::BTreeSet::new();
    for source in &sources.nodes {
        validate_source(source, "/api/mesh/local")?;
        if !identities.insert(&source.node_id) {
            bail!("duplicate Operations source {}", source.node_id);
        }
    }
    if let Some(contributor) = &sources.contributor {
        validate_source(contributor, "/api/status")?;
    }
    match (&sources.contributor, &sources.contributor_node) {
        (Some(contributor), Some(node)) => {
            if node.get("node_id").and_then(Value::as_str) != Some(contributor.node_id.as_str()) {
                bail!("Operations contributor node identity does not match its source");
            }
        }
        (None, None) => {}
        _ => bail!("Operations contributor source and node metadata must be configured together"),
    }
    Ok(sources)
}

fn validate_source(source: &HttpSource, expected_path: &str) -> Result<()> {
    if source.node_id.is_empty()
        || !source
            .node_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        bail!("invalid Operations source node identity");
    }
    let url = Url::parse(&source.endpoint).context("invalid Operations source endpoint")?;
    if url.scheme() != "https"
        || url.path() != expected_path
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
    {
        bail!("Operations source endpoint must be HTTPS {expected_path}");
    }
    if source.address.ip().is_unspecified() || source.address.port() == 0 {
        bail!("invalid Operations source address");
    }
    Ok(())
}

fn prepare_source(source: HttpSource, tls_ca: &Certificate) -> Result<PreparedSource> {
    let url = Url::parse(&source.endpoint)?;
    let hostname = url
        .host_str()
        .ok_or_else(|| anyhow!("Operations source endpoint has no hostname"))?;
    let client = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .add_root_certificate(tls_ca.clone())
        .resolve(hostname, source.address)
        .build()
        .context("failed to build Operations source client")?;
    Ok(PreparedSource { source, client })
}

fn prepare_source_for_node(
    mut source: HttpSource,
    local_node_id: &str,
    tls_ca: &Certificate,
) -> Result<PreparedSource> {
    if source.node_id == local_node_id {
        source
            .address
            .set_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    }
    prepare_source(source, tls_ca)
}

async fn assemble_leader_snapshot(
    controller: &OperationsControllerState,
    nodes: &[PreparedSource],
    contributor: Option<&PreparedSource>,
    contributor_node: Option<&Value>,
    topology_links: &[Value],
    stale_after_ms: u64,
    request_timeout_ms: u64,
) -> Result<Value> {
    if !controller.lease_is_current(now_unix_ms(), 0) {
        bail!("collector lease expired before fleet polling");
    }
    if contributor.is_some() != contributor_node.is_some() {
        bail!("Operations contributor source configuration is inconsistent");
    }
    let request_timeout = Duration::from_millis(request_timeout_ms);
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_NODE_POLLS));
    let mut tasks = Vec::with_capacity(nodes.len());
    for prepared in nodes {
        let client = prepared.client.clone();
        let source = prepared.source.clone();
        let node_id = source.node_id.clone();
        let semaphore = Arc::clone(&semaphore);
        tasks.push((
            node_id,
            tokio::spawn(async move {
                let _permit = semaphore
                    .acquire_owned()
                    .await
                    .context("Operations poll semaphore closed")?;
                fetch_json(
                    &client,
                    &source.endpoint,
                    request_timeout,
                    MAX_SOURCE_RESPONSE_BYTES,
                )
                .await
            }),
        ));
    }
    let contributor_task = contributor.map(|prepared| {
        let client = prepared.client.clone();
        let endpoint = prepared.source.endpoint.clone();
        let node_id = prepared.source.node_id.clone();
        let semaphore = Arc::clone(&semaphore);
        (
            node_id,
            tokio::spawn(async move {
                let _permit = semaphore
                    .acquire_owned()
                    .await
                    .context("Operations poll semaphore closed")?;
                fetch_json(
                    &client,
                    &endpoint,
                    request_timeout,
                    MAX_SOURCE_RESPONSE_BYTES,
                )
                .await
            }),
        )
    });

    let mut snapshots = Vec::with_capacity(nodes.len());
    for (node_id, task) in tasks {
        match task.await {
            Ok(Ok(snapshot)) => snapshots.push(NodeSnapshot {
                expected_node_id: node_id,
                snapshot: Some(snapshot),
                error: None,
            }),
            Ok(Err(error)) => snapshots.push(NodeSnapshot {
                expected_node_id: node_id,
                snapshot: None,
                error: Some(error.to_string()),
            }),
            Err(error) => snapshots.push(NodeSnapshot {
                expected_node_id: node_id,
                snapshot: None,
                error: Some(error.to_string()),
            }),
        }
    }
    let contributor_poll = match contributor_task {
        Some((node_id, task)) => Some((node_id, task.await)),
        None => None,
    };
    let now = now_unix_ms();
    let (contributor, contributor_source) = match (contributor_poll, contributor_node) {
        (Some((node_id, Ok(Ok(status)))), Some(node)) => {
            let mut node = node.clone();
            if let Some(object) = node.as_object_mut() {
                object.insert("updated_unix_ms".to_owned(), Value::from(now));
            }
            (
                Some(status),
                Some(NodeSnapshot {
                    expected_node_id: node_id,
                    snapshot: Some(serde_json::json!({
                        "updated_unix_ms": now,
                        "node": node,
                    })),
                    error: None,
                }),
            )
        }
        (Some((node_id, Ok(Err(error)))), Some(_)) => (
            None,
            Some(NodeSnapshot {
                expected_node_id: node_id,
                snapshot: None,
                error: Some(error.to_string()),
            }),
        ),
        (Some((node_id, Err(error))), Some(_)) => (
            None,
            Some(NodeSnapshot {
                expected_node_id: node_id,
                snapshot: None,
                error: Some(error.to_string()),
            }),
        ),
        (None, None) => (None, None),
        _ => bail!("Operations contributor source configuration is inconsistent"),
    };
    if !controller.lease_is_current(now, 0) {
        bail!("collector lease expired while polling the fleet");
    }
    assemble_operations_snapshot(
        controller,
        &snapshots,
        contributor,
        contributor_source.as_slice(),
        topology_links.to_vec(),
        now,
        stale_after_ms,
    )
}

async fn copy_leader_snapshot(
    controller: &OperationsControllerState,
    stale_after_ms: u64,
    request_timeout_ms: u64,
    tls_ca: &Certificate,
    cached_leader: &mut Option<(String, SocketAddr, PreparedSource)>,
) -> Result<Value> {
    let prepared = get_or_prepare_leader_source(controller, tls_ca, cached_leader)?;
    let snapshot = fetch_json(
        &prepared.client,
        &prepared.source.endpoint,
        Duration::from_millis(request_timeout_ms),
        MAX_OPERATIONS_SNAPSHOT_BYTES,
    )
    .await?;
    let now = now_unix_ms();
    if !controller.lease_is_current(now, 0)
        || !snapshot_matches_controller(&snapshot, controller, now, stale_after_ms)
    {
        bail!("leader snapshot does not match the current committed generation");
    }
    Ok(snapshot)
}

fn get_or_prepare_leader_source<'a>(
    controller: &OperationsControllerState,
    tls_ca: &Certificate,
    cached_leader: &'a mut Option<(String, SocketAddr, PreparedSource)>,
) -> Result<&'a PreparedSource> {
    let cache_hit = matches!(
        cached_leader.as_ref(),
        Some((endpoint, address, _))
            if endpoint == &controller.snapshot_endpoint
                && *address == controller.snapshot_address
    );
    if !cache_hit {
        let source = HttpSource {
            node_id: controller.assignment.leader_node_id.clone(),
            endpoint: controller.snapshot_endpoint.clone(),
            address: controller.snapshot_address,
        };
        validate_source(&source, "/api/mesh")?;
        let prepared = prepare_source(source, tls_ca)?;
        *cached_leader = Some((
            controller.snapshot_endpoint.clone(),
            controller.snapshot_address,
            prepared,
        ));
    }
    Ok(&cached_leader
        .as_ref()
        .expect("leader source was prepared above")
        .2)
}

async fn fetch_json(
    client: &Client,
    endpoint: &str,
    request_timeout: Duration,
    max_bytes: usize,
) -> Result<Value> {
    let bytes = timeout(request_timeout, async {
        let mut response = client
            .get(endpoint)
            .send()
            .await?
            .error_for_status()
            .context("Operations source returned an error status")?;
        let declared = response.content_length().unwrap_or_default();
        if declared > max_bytes as u64 {
            bail!("Operations source response exceeds {max_bytes} bytes");
        }
        let initial_capacity = usize::try_from(declared)
            .unwrap_or(0)
            .min(max_bytes)
            .min(64 * 1024);
        let mut bytes = Vec::with_capacity(initial_capacity);
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                bail!("Operations source response exceeds {max_bytes} bytes");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok::<Vec<u8>, anyhow::Error>(bytes)
    })
    .await
    .context("Operations source request timed out")??;
    serde_json::from_slice(&bytes).context("failed to decode Operations source response")
}

fn ensure_secure_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("invalid snapshot path {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to secure {}", parent.display()))?;
    }
    Ok(())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_validation_requires_exact_https_routes() {
        let source = HttpSource {
            node_id: "edge-london".to_owned(),
            endpoint: "https://ops.example.com:19444/api/mesh/local".to_owned(),
            address: "192.0.2.1:19444".parse().unwrap(),
        };
        assert!(validate_source(&source, "/api/mesh/local").is_ok());
        assert!(validate_source(&source, "/api/mesh").is_err());

        let mut insecure = source;
        insecure.endpoint = "http://ops.example.com/api/mesh/local".to_owned();
        assert!(validate_source(&insecure, "/api/mesh/local").is_err());
    }

    /// A self-signed CA (P-256, CN needletail-test-ca, its key discarded):
    /// what the source client is built to trust.
    const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBbzCCARagAwIBAgIUfEzHXHnFB2jLakZWIKNmVNJLtDcwCgYIKoZIzj0EAwIw\n\
HTEbMBkGA1UEAwwSbmVlZGxldGFpbC10ZXN0LWNhMCAXDTI2MTEyNDAwNTcyNloY\n\
DzIxMjYxMDMxMDA1NzI2WjAdMRswGQYDVQQDDBJuZWVkbGV0YWlsLXRlc3QtY2Ew\n\
WTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAQ701u4EyHjha9rzURslTy1IAhiqY4c\n\
KKTPU3AwS/6Nz7u2v6kOsVsUyls2PusQiVrDGlcn7ZfUSJw6f09YmiiEozIwMDAd\n\
BgNVHQ4EFgQUzRyllnxAakCEcxF5Y5A3OfcVsyAwDwYDVR0TAQH/BAUwAwEB/zAK\n\
BggqhkjOPQQDAgNHADBEAiB3I45PPUO/JLZ+tU1ZTZyp7m1QvIPjCtnmi2PSgi4n\n\
VQIgANk4mweQydW7XF9YEqfJexpnVf8UUNG9XtvAv2IRhAc=\n\
-----END CERTIFICATE-----\n";

    #[test]
    fn local_source_uses_loopback_instead_of_public_hairpinning() {
        let source = HttpSource {
            node_id: "edge-london".to_owned(),
            endpoint: "https://ops.example.com:19444/api/mesh/local".to_owned(),
            address: "192.0.2.1:19444".parse().unwrap(),
        };
        let tls_ca = Certificate::from_pem(TEST_CA_PEM.as_bytes()).unwrap();
        let prepared = prepare_source_for_node(source, "edge-london", &tls_ca).unwrap();
        assert_eq!(prepared.source.address, "127.0.0.1:19444".parse().unwrap());
    }

    #[test]
    fn follower_caches_leader_source_until_endpoint_or_address_changes() {
        use needletail::operations_controller::{
            CONTROLLER_AUTHORITY, CONTROLLER_STATE_SCHEMA,
        };
        use needletail::operations_entrypoint::OperationsCollectorAssignment;

        let tls_ca = Certificate::from_pem(TEST_CA_PEM.as_bytes()).unwrap();
        let mut controller = OperationsControllerState {
            schema: CONTROLLER_STATE_SCHEMA.to_owned(),
            assignment: OperationsCollectorAssignment {
                schema_version: 1,
                authority: CONTROLLER_AUTHORITY.to_owned(),
                term: 5,
                fencing_generation: 5,
                leader_node_id: "edge-london".to_owned(),
                leader_region: "europe-west2".to_owned(),
                quorum_healthy: true,
                voters_online: 3,
                voters_total: 3,
                committed_at_unix_ms: 1_000,
                lease_expires_unix_ms: 16_000,
                public_endpoint: "https://ops-london.example.com/mesh".to_owned(),
            },
            snapshot_endpoint: "https://ops-london.example.com:19444/api/mesh".to_owned(),
            snapshot_address: "192.0.2.10:19444".parse().unwrap(),
            leadership_acquired_unix_ms: 1_000,
            observed_at_unix_ms: 1_000,
        };
        let mut cached = None;
        let first_ptr = get_or_prepare_leader_source(&controller, &tls_ca, &mut cached).unwrap()
            as *const PreparedSource;
        let second_ptr = get_or_prepare_leader_source(&controller, &tls_ca, &mut cached).unwrap()
            as *const PreparedSource;
        assert_eq!(first_ptr, second_ptr);

        controller.snapshot_endpoint = "https://ops-tokyo.example.com:19444/api/mesh".to_owned();
        controller.snapshot_address = "192.0.2.20:19444".parse().unwrap();
        let updated = get_or_prepare_leader_source(&controller, &tls_ca, &mut cached).unwrap();
        assert_eq!(updated.source.endpoint, controller.snapshot_endpoint);
        assert_eq!(updated.source.address, controller.snapshot_address);
    }
}
