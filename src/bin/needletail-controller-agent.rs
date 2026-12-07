use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use etcd_client::{
    Certificate, Client, ConnectOptions, Identity, LeaderKey, ProclaimOptions, ResignOptions,
    TlsOptions,
};
use needletail::operations_assignment_publisher::OperationsAssignmentPublisher;
use needletail::operations_controller::{
    read_controller_state, write_controller_state, OperationsCandidate, OperationsControllerState,
    CONTROLLER_AUTHORITY, CONTROLLER_CANDIDATE_SCHEMA,
};
use needletail::operations_entrypoint::{
    OperationsCollectorAssignment, OperationsEntrypointPolicy,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{interval, sleep, timeout, timeout_at, Instant, MissedTickBehavior};

const COMMITTED_RECORD_SCHEMA: &str = "needletail.operations-committed-leader.v1";
const VOTER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const RELEASE_LEADERSHIP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Parser)]
#[command(
    name = "needletail-controller-agent",
    about = "Project an etcd-quorum Operations election into fail-closed local state"
)]
struct Args {
    #[arg(long, env = "NEEDLETAIL_NODE_ID")]
    node_id: String,

    #[arg(long, env = "NEEDLETAIL_REGION")]
    region: String,

    #[arg(long, env = "NEEDLETAIL_OPS_PUBLIC_ENDPOINT")]
    public_endpoint: String,

    #[arg(long, env = "NEEDLETAIL_OPS_SNAPSHOT_ENDPOINT")]
    snapshot_endpoint: String,

    #[arg(long, env = "NEEDLETAIL_OPS_SNAPSHOT_ADDRESS")]
    snapshot_address: std::net::SocketAddr,

    #[arg(
        long = "etcd-endpoint",
        env = "NEEDLETAIL_CONTROLLER_ETCD_ENDPOINTS",
        value_delimiter = ',',
        required = true
    )]
    etcd_endpoints: Vec<String>,

    #[arg(long, env = "NEEDLETAIL_CONTROLLER_ETCD_CA_CERT")]
    etcd_ca_cert: PathBuf,

    #[arg(long, env = "NEEDLETAIL_CONTROLLER_ETCD_CLIENT_CERT")]
    etcd_client_cert: PathBuf,

    #[arg(long, env = "NEEDLETAIL_CONTROLLER_ETCD_CLIENT_KEY")]
    etcd_client_key: PathBuf,

    #[arg(
        long,
        env = "NEEDLETAIL_CONTROLLER_ELECTION_NAME",
        default_value = "/needletail/operations/collector"
    )]
    election_name: String,

    #[arg(long, env = "NEEDLETAIL_CONTROLLER_CANDIDATE", default_value_t = false)]
    candidate: bool,

    #[arg(
        long,
        env = "NEEDLETAIL_CONTROLLER_LEASE_TTL_SECONDS",
        default_value_t = 15
    )]
    lease_ttl_seconds: i64,

    #[arg(
        long,
        env = "NEEDLETAIL_CONTROLLER_RENEW_INTERVAL_MS",
        default_value_t = 3_000
    )]
    renew_interval_ms: u64,

    #[arg(
        long,
        env = "NEEDLETAIL_CONTROLLER_OBSERVE_INTERVAL_MS",
        default_value_t = 500
    )]
    observe_interval_ms: u64,

    #[arg(long, env = "NEEDLETAIL_OPS_ASSIGNMENT_FILE")]
    assignment_file: PathBuf,

    #[arg(long, env = "NEEDLETAIL_CONTROLLER_STATE_FILE")]
    controller_state_file: PathBuf,

    #[arg(long, env = "NEEDLETAIL_OPS_ENTRYPOINT_HOST")]
    entrypoint_host: String,

    #[arg(
        long = "allowed-endpoint",
        env = "NEEDLETAIL_OPS_ALLOWED_ENDPOINTS",
        value_delimiter = ',',
        required = true
    )]
    allowed_endpoints: Vec<String>,

    #[arg(
        long,
        env = "NEEDLETAIL_OPS_LEASE_SAFETY_MARGIN_MS",
        default_value_t = 5_000
    )]
    lease_safety_margin_ms: u64,

    #[arg(
        long,
        env = "NEEDLETAIL_OPS_MAX_CLOCK_SKEW_MS",
        default_value_t = 1_000
    )]
    max_clock_skew_ms: u64,
}

#[derive(Clone)]
struct EtcdConnection {
    endpoints: Vec<String>,
    options: ConnectOptions,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CommittedLeaderRecord {
    schema: String,
    assignment: OperationsCollectorAssignment,
    candidate: OperationsCandidate,
    leadership_acquired_unix_ms: u64,
}

impl CommittedLeaderRecord {
    fn validate(&self) -> Result<()> {
        if self.schema != COMMITTED_RECORD_SCHEMA {
            bail!("unsupported committed-leader schema");
        }
        self.candidate.validate().map_err(|error| anyhow!(error))?;
        if self.assignment.authority != CONTROLLER_AUTHORITY
            || self.assignment.leader_node_id != self.candidate.node_id
            || self.assignment.leader_region != self.candidate.region
            || self.assignment.public_endpoint != self.candidate.public_endpoint
            || self.assignment.term == 0
            || self.assignment.fencing_generation == 0
            || self.leadership_acquired_unix_ms == 0
            || self.leadership_acquired_unix_ms > self.assignment.committed_at_unix_ms
        {
            bail!("committed assignment does not match the elected candidate");
        }
        Ok(())
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Copy)]
struct PublishedRevision {
    mod_revision: i64,
    lease_id: i64,
    lease_expires_unix_ms: u64,
}

struct VoterProber {
    endpoints: Vec<String>,
    options: ConnectOptions,
    clients: Vec<Option<Client>>,
}

impl VoterProber {
    fn new(connection: &EtcdConnection) -> Self {
        let len = connection.endpoints.len();
        Self {
            endpoints: connection.endpoints.clone(),
            options: connection.options.clone().with_require_leader(false),
            clients: vec![None; len],
        }
    }

    async fn probe(&mut self) -> u16 {
        let voters_total = self.endpoints.len();
        let quorum = voters_total / 2 + 1;
        let deadline = Instant::now() + VOTER_PROBE_TIMEOUT;
        let mut probes = JoinSet::new();
        for (idx, endpoint) in self.endpoints.iter().enumerate() {
            let endpoint = endpoint.clone();
            let options = self.options.clone();
            let cached = self.clients[idx].clone();
            probes.spawn(async move {
                if let Some(mut client) = cached {
                    if client.status().await.is_ok() {
                        return (idx, Some(client), true);
                    }
                    return (idx, None, false);
                }
                let Ok(mut client) = Client::connect([endpoint], Some(options)).await else {
                    return (idx, None, false);
                };
                if client.status().await.is_ok() {
                    (idx, Some(client), true)
                } else {
                    (idx, None, false)
                }
            });
        }
        let mut completed = vec![false; voters_total];
        let mut online = 0_u16;
        let mut timed_out = false;
        loop {
            match timeout_at(deadline, probes.join_next()).await {
                Ok(Some(Ok((idx, client, ok)))) => {
                    completed[idx] = true;
                    self.clients[idx] = client;
                    if ok {
                        online = online.saturating_add(1);
                        if usize::from(online) >= quorum {
                            while let Some(ready) = probes.try_join_next() {
                                if let Ok((ready_idx, ready_client, ready_ok)) = ready {
                                    completed[ready_idx] = true;
                                    self.clients[ready_idx] = ready_client;
                                    if ready_ok {
                                        online = online.saturating_add(1);
                                    }
                                }
                            }
                            probes.abort_all();
                            break;
                        }
                    }
                }
                Ok(Some(Err(_))) => {}
                Ok(None) => break,
                Err(_) => {
                    timed_out = true;
                    probes.abort_all();
                    break;
                }
            }
        }
        if timed_out {
            for (idx, done) in completed.into_iter().enumerate() {
                if !done {
                    self.clients[idx] = None;
                }
            }
        }
        online
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    needletail::pqc_tls::install_pqc_crypto_provider();
    let args = Args::parse();
    validate_args(&args)?;
    ensure_secure_state_parent(&args.assignment_file)?;
    ensure_secure_state_parent(&args.controller_state_file)?;

    let candidate = OperationsCandidate {
        schema: CONTROLLER_CANDIDATE_SCHEMA.to_owned(),
        node_id: args.node_id.clone(),
        region: args.region.clone(),
        public_endpoint: args.public_endpoint.clone(),
        snapshot_endpoint: args.snapshot_endpoint.clone(),
        snapshot_address: args.snapshot_address,
    };
    candidate.validate().map_err(|error| anyhow!(error))?;
    let connection = EtcdConnection {
        endpoints: args.etcd_endpoints.clone(),
        options: etcd_connect_options(&args)?,
    };
    let observer = tokio::spawn(observer_loop(
        connection.clone(),
        args.election_name.clone(),
        args.assignment_file.clone(),
        args.controller_state_file.clone(),
        args.entrypoint_host.clone(),
        args.allowed_endpoints.clone(),
        args.lease_safety_margin_ms,
        args.max_clock_skew_ms,
        args.lease_ttl_seconds as u64 * 1_000,
        args.observe_interval_ms,
    ));

    if args.candidate {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut signal_task = AbortOnDrop(tokio::spawn(async move {
            let result = shutdown_signal().await;
            let _ = shutdown_tx.send(true);
            result
        }));
        let campaign_result =
            campaign_forever(&args, &connection, &candidate, shutdown_rx).await;
        if signal_task.0.is_finished() {
            (&mut signal_task.0)
                .await
                .context("controller shutdown signal task failed")??;
        }
        campaign_result?;
    } else {
        shutdown_signal().await?;
    }
    observer.abort();
    Ok(())
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                result.context("failed to wait for SIGINT")?;
            }
            _ = sigterm.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .context("failed to wait for controller shutdown signal")
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    while !*shutdown_rx.borrow_and_update() {
        if shutdown_rx.changed().await.is_err() {
            return;
        }
    }
}

fn validate_args(args: &Args) -> Result<()> {
    if args.etcd_endpoints.len() < 3 || args.etcd_endpoints.len().is_multiple_of(2) {
        bail!("the controller requires an odd etcd voter set of at least three members");
    }
    if args
        .etcd_endpoints
        .iter()
        .any(|endpoint| !endpoint.starts_with("https://"))
    {
        bail!("all etcd endpoints must use HTTPS");
    }
    if !(5..=60).contains(&args.lease_ttl_seconds) {
        bail!("the controller lease TTL must be between 5 and 60 seconds");
    }
    if args.renew_interval_ms == 0
        || args.renew_interval_ms >= (args.lease_ttl_seconds as u64 * 1_000) / 2
    {
        bail!("the renew interval must be positive and shorter than half the lease TTL");
    }
    if args.observe_interval_ms == 0 {
        bail!("the observe interval must be positive");
    }
    Ok(())
}

fn etcd_connect_options(args: &Args) -> Result<ConnectOptions> {
    let ca = fs::read(&args.etcd_ca_cert)
        .with_context(|| format!("failed to read {}", args.etcd_ca_cert.display()))?;
    let cert = fs::read(&args.etcd_client_cert)
        .with_context(|| format!("failed to read {}", args.etcd_client_cert.display()))?;
    let key = fs::read(&args.etcd_client_key)
        .with_context(|| format!("failed to read {}", args.etcd_client_key.display()))?;
    let tls = TlsOptions::new()
        .ca_certificate(Certificate::from_pem(ca))
        .identity(Identity::from_pem(cert, key));
    Ok(ConnectOptions::new()
        .with_tls(tls)
        .with_connect_timeout(Duration::from_secs(3))
        .with_timeout(Duration::from_secs(5))
        .with_keep_alive(Duration::from_secs(2), Duration::from_secs(3))
        .with_keep_alive_while_idle(true)
        .with_require_leader(true))
}

async fn connect(connection: &EtcdConnection) -> Result<Client> {
    Client::connect(
        connection.endpoints.clone(),
        Some(connection.options.clone()),
    )
    .await
    .context("failed to connect to the controller quorum")
}

async fn campaign_forever(
    args: &Args,
    connection: &EtcdConnection,
    candidate: &OperationsCandidate,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let mut voter_prober = VoterProber::new(connection);
    loop {
        if *shutdown_rx.borrow() {
            return Ok(());
        }
        match campaign_once(args, connection, candidate, &mut voter_prober, &mut shutdown_rx).await {
            Ok(()) => {
                if *shutdown_rx.borrow() {
                    return Ok(());
                }
            }
            Err(error) => eprintln!("Operations campaign ended: {error:#}"),
        }
        tokio::select! {
            _ = sleep(Duration::from_secs(1)) => {}
            _ = wait_for_shutdown(&mut shutdown_rx) => return Ok(()),
        }
    }
}

async fn campaign_once(
    args: &Args,
    connection: &EtcdConnection,
    candidate: &OperationsCandidate,
    voter_prober: &mut VoterProber,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    if *shutdown_rx.borrow() {
        return Ok(());
    }
    let mut client = tokio::select! {
        result = connect(connection) => result?,
        _ = wait_for_shutdown(shutdown_rx) => return Ok(()),
    };
    let lease = tokio::select! {
        result = client.lease_grant(args.lease_ttl_seconds, None) => {
            result.context("failed to grant an Operations election lease")?
        }
        _ = wait_for_shutdown(shutdown_rx) => return Ok(()),
    };
    let lease_id = lease.id();
    let mut leader: Option<LeaderKey> = None;
    let outcome = run_leased_campaign(
        args,
        connection,
        candidate,
        &mut client,
        lease_id,
        &mut leader,
        voter_prober,
        shutdown_rx,
    )
    .await;
    release_leadership(&mut client, leader.as_ref(), lease_id).await;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_leased_campaign(
    args: &Args,
    connection: &EtcdConnection,
    candidate: &OperationsCandidate,
    client: &mut Client,
    lease_id: i64,
    leader_slot: &mut Option<LeaderKey>,
    voter_prober: &mut VoterProber,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let (mut keeper, mut keepalive_stream) = client
        .lease_keep_alive(lease_id)
        .await
        .context("failed to open the Operations lease keepalive")?;
    let (lease_health_tx, mut lease_health_rx) = watch::channel(None::<(i64, u64)>);
    let renew_interval = Duration::from_millis(args.renew_interval_ms);
    let mut keepalive_task = AbortOnDrop(tokio::spawn(async move {
        let mut ticker = interval(renew_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if lease_health_tx.is_closed() {
                break;
            }
            keeper
                .keep_alive()
                .await
                .context("failed to renew the Operations election lease")?;
            let response = timeout(Duration::from_secs(3), keepalive_stream.message())
                .await
                .context("timed out waiting for the renewed Operations lease")??
                .ok_or_else(|| anyhow!("Operations lease keepalive stream ended"))?;
            if response.ttl() <= 0 {
                bail!("the Operations election lease expired");
            }
            lease_health_tx
                .send(Some((response.ttl(), now_unix_ms())))
                .map_err(|_| anyhow!("Operations lease observer closed"))?;
        }
        Ok::<(), anyhow::Error>(())
    }));
    tokio::select! {
        result = timeout(Duration::from_secs(3), async {
            while lease_health_rx.borrow().is_none() {
                lease_health_rx
                    .changed()
                    .await
                    .map_err(|_| anyhow!("Operations lease keepalive ended"))?;
            }
            Ok::<(), anyhow::Error>(())
        }) => {
            result.context("timed out waiting for the initial Operations lease")??;
        }
        _ = wait_for_shutdown(shutdown_rx) => return Ok(()),
    }

    let proposal = serde_json::to_vec(candidate)?;
    let mut campaign = tokio::select! {
        result = client.campaign(args.election_name.clone(), proposal, lease_id) => {
            result.context("failed to campaign for Operations leadership")?
        }
        result = &mut keepalive_task.0 => {
            return Err(joined_keepalive_error(result));
        }
        _ = wait_for_shutdown(shutdown_rx) => return Ok(()),
    };
    let leader = campaign
        .take_leader()
        .ok_or_else(|| anyhow!("the election response omitted its leader key"))?;
    *leader_slot = Some(leader.clone());
    let generation =
        u64::try_from(leader.rev()).context("the election returned an invalid revision")?;
    if generation == 0 {
        bail!("the election returned generation zero");
    }
    println!(
        "Operations leadership acquired node={} generation={generation}",
        candidate.node_id
    );

    let acquired_at_unix_ms = now_unix_ms();
    let mut fencing_generation = generation;
    let mut ticker = interval(Duration::from_millis(args.renew_interval_ms));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = wait_for_shutdown(shutdown_rx) => return Ok(()),
        }
        if keepalive_task.0.is_finished() {
            return Err(joined_keepalive_error((&mut keepalive_task.0).await));
        }
        let (ttl, observed_at_unix_ms) = lease_health_rx
            .borrow()
            .as_ref()
            .copied()
            .ok_or_else(|| anyhow!("Operations lease health is unavailable"))?;
        let lease_expires_unix_ms =
            observed_at_unix_ms.saturating_add((ttl as u64).saturating_mul(1_000));
        if lease_expires_unix_ms <= now_unix_ms().saturating_add(args.lease_safety_margin_ms) {
            bail!("the Operations election lease is inside its safety margin");
        }
        let voters_online = tokio::select! {
            online = voter_prober.probe() => online,
            _ = wait_for_shutdown(shutdown_rx) => return Ok(()),
        };
        let voters_total =
            u16::try_from(connection.endpoints.len()).context("the etcd voter set is too large")?;
        if voters_online <= voters_total / 2 {
            bail!(
                "controller quorum is not observable: {voters_online}/{voters_total} voters online"
            );
        }
        let now = now_unix_ms();
        if lease_expires_unix_ms <= now.saturating_add(args.lease_safety_margin_ms) {
            bail!("the Operations election lease became unsafe while probing voters");
        }
        let assignment = OperationsCollectorAssignment {
            schema_version: 1,
            authority: CONTROLLER_AUTHORITY.to_owned(),
            term: generation,
            fencing_generation,
            leader_node_id: candidate.node_id.clone(),
            leader_region: candidate.region.clone(),
            quorum_healthy: true,
            voters_online,
            voters_total,
            committed_at_unix_ms: now,
            lease_expires_unix_ms,
            public_endpoint: candidate.public_endpoint.clone(),
        };
        let record = CommittedLeaderRecord {
            schema: COMMITTED_RECORD_SCHEMA.to_owned(),
            assignment,
            candidate: candidate.clone(),
            leadership_acquired_unix_ms: acquired_at_unix_ms,
        };
        record.validate()?;
        let proclaim_response = tokio::select! {
            result = client.proclaim(
                serde_json::to_vec(&record)?,
                Some(ProclaimOptions::new().with_leader(leader.clone())),
            ) => result.context("failed to commit the refreshed Operations assignment")?,
            _ = wait_for_shutdown(shutdown_rx) => return Ok(()),
        };
        fencing_generation = next_fencing_generation_after_proclaim(
            fencing_generation,
            proclaim_response.header().map(|header| header.revision()),
        );
    }
}

fn next_fencing_generation_after_proclaim(current: u64, proclaim_revision: Option<i64>) -> u64 {
    match proclaim_revision.and_then(|rev| u64::try_from(rev).ok()) {
        Some(rev) if rev > current => rev,
        _ => current.saturating_add(1),
    }
}

async fn release_leadership(client: &mut Client, leader: Option<&LeaderKey>, lease_id: i64) {
    let _ = timeout(RELEASE_LEADERSHIP_TIMEOUT, async {
        if let Some(leader) = leader {
            let _ = client
                .resign(Some(ResignOptions::new().with_leader(leader.clone())))
                .await;
        }
        let _ = client.lease_revoke(lease_id).await;
    })
    .await;
}

fn joined_keepalive_error(
    result: std::result::Result<Result<()>, tokio::task::JoinError>,
) -> anyhow::Error {
    match result {
        Ok(Ok(())) => anyhow!("Operations lease keepalive ended unexpectedly"),
        Ok(Err(error)) => error,
        Err(error) => anyhow!("Operations lease keepalive task failed: {error}"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn observer_loop(
    connection: EtcdConnection,
    election_name: String,
    assignment_file: PathBuf,
    controller_state_file: PathBuf,
    entrypoint_host: String,
    allowed_endpoints: Vec<String>,
    lease_safety_margin_ms: u64,
    max_clock_skew_ms: u64,
    max_lease_duration_ms: u64,
    observe_interval_ms: u64,
) {
    let policy = match OperationsEntrypointPolicy::new(
        CONTROLLER_AUTHORITY.to_owned(),
        entrypoint_host,
        allowed_endpoints,
        lease_safety_margin_ms,
        max_clock_skew_ms,
        max_lease_duration_ms,
    ) {
        Ok(policy) => policy,
        Err(error) => {
            eprintln!("invalid Operations publication policy: {error}");
            return;
        }
    };
    let publisher = Arc::new(OperationsAssignmentPublisher::new(assignment_file, policy));
    let mut client: Option<Client> = None;
    let mut last_published: Option<PublishedRevision> = None;
    let mut already_withdrawn = false;
    loop {
        if client.is_none() {
            match connect(&connection).await {
                Ok(connected) => client = Some(connected),
                Err(error) => {
                    last_published = None;
                    withdraw_if_expired_blocking(
                        &publisher,
                        &controller_state_file,
                        lease_safety_margin_ms,
                        &mut already_withdrawn,
                    )
                    .await;
                    eprintln!("Operations observer disconnected: {error:#}");
                    sleep(Duration::from_millis(observe_interval_ms)).await;
                    continue;
                }
            }
        }
        let observed = timeout(
            Duration::from_secs(5),
            client
                .as_mut()
                .expect("client was connected above")
                .leader(election_name.clone()),
        )
        .await;
        match observed {
            Ok(Ok(response)) => {
                if let Some(kv) = response.kv() {
                    let mod_revision = kv.mod_revision();
                    let lease_id = kv.lease();
                    let unchanged = last_published.is_some_and(|prev| {
                        prev.mod_revision == mod_revision && prev.lease_id == lease_id
                    });
                    if unchanged {
                        if let Some(prev) = last_published {
                            if prev.lease_expires_unix_ms
                                <= now_unix_ms().saturating_add(lease_safety_margin_ms)
                            {
                                last_published = None;
                                withdraw_if_expired_blocking(
                                    &publisher,
                                    &controller_state_file,
                                    lease_safety_margin_ms,
                                    &mut already_withdrawn,
                                )
                                .await;
                            }
                        }
                    } else {
                        let bytes = kv.value().to_vec();
                        let publisher_clone = Arc::clone(&publisher);
                        let state_path = controller_state_file.clone();
                        let publish_result = tokio::task::spawn_blocking(move || {
                            publish_observed_record(
                                &bytes,
                                &publisher_clone,
                                &state_path,
                                lease_safety_margin_ms,
                            )
                        })
                        .await;
                        match publish_result {
                            Ok(Ok(lease_expires_unix_ms)) => {
                                last_published = Some(PublishedRevision {
                                    mod_revision,
                                    lease_id,
                                    lease_expires_unix_ms,
                                });
                                already_withdrawn = false;
                            }
                            Ok(Err(error)) => {
                                last_published = None;
                                withdraw_if_expired_blocking(
                                    &publisher,
                                    &controller_state_file,
                                    lease_safety_margin_ms,
                                    &mut already_withdrawn,
                                )
                                .await;
                                eprintln!("Operations observer rejected leader record: {error:#}");
                            }
                            Err(error) => {
                                last_published = None;
                                eprintln!("Operations observer publish task failed: {error}");
                            }
                        }
                    }
                } else {
                    last_published = None;
                    withdraw_if_expired_blocking(
                        &publisher,
                        &controller_state_file,
                        lease_safety_margin_ms,
                        &mut already_withdrawn,
                    )
                    .await;
                }
            }
            Ok(Err(error)) => {
                eprintln!("Operations observer request failed: {error}");
                client = None;
                last_published = None;
                withdraw_if_expired_blocking(
                    &publisher,
                    &controller_state_file,
                    lease_safety_margin_ms,
                    &mut already_withdrawn,
                )
                .await;
            }
            Err(_) => {
                eprintln!("Operations observer request timed out");
                client = None;
                last_published = None;
                withdraw_if_expired_blocking(
                    &publisher,
                    &controller_state_file,
                    lease_safety_margin_ms,
                    &mut already_withdrawn,
                )
                .await;
            }
        }
        sleep(Duration::from_millis(observe_interval_ms)).await;
    }
}

async fn withdraw_if_expired_blocking(
    publisher: &Arc<OperationsAssignmentPublisher>,
    controller_state_file: &Path,
    safety_margin_ms: u64,
    already_withdrawn: &mut bool,
) {
    if *already_withdrawn {
        return;
    }
    let publisher = Arc::clone(publisher);
    let path = controller_state_file.to_path_buf();
    match tokio::task::spawn_blocking(move || {
        withdraw_if_expired(&publisher, &path, safety_margin_ms)
    })
    .await
    {
        Ok(withdrawn) => *already_withdrawn = withdrawn,
        Err(error) => eprintln!("Operations withdrawal task failed: {error}"),
    }
}

fn publish_observed_record(
    bytes: &[u8],
    publisher: &OperationsAssignmentPublisher,
    controller_state_file: &Path,
    safety_margin_ms: u64,
) -> Result<u64> {
    let record = serde_json::from_slice::<CommittedLeaderRecord>(bytes)
        .context("failed to decode the committed leader record")?;
    record.validate()?;
    let now = now_unix_ms();
    let lease_expires_unix_ms = record.assignment.lease_expires_unix_ms;
    if lease_expires_unix_ms <= now.saturating_add(safety_margin_ms) {
        bail!("the committed leader lease is no longer safe");
    }
    publisher
        .publish_committed(&record.assignment, now)
        .context("failed to publish the committed assignment")?;
    let state = OperationsControllerState::from_assignment(
        record.assignment,
        &record.candidate,
        record.leadership_acquired_unix_ms,
        now,
    )
    .map_err(|error| anyhow!(error))?;
    write_controller_state(controller_state_file, &state)
        .context("failed to publish local controller state")?;
    Ok(lease_expires_unix_ms)
}

fn withdraw_if_expired(
    publisher: &OperationsAssignmentPublisher,
    controller_state_file: &Path,
    safety_margin_ms: u64,
) -> bool {
    let mut state = match read_controller_state(controller_state_file) {
        Ok(state) => state,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if !state.assignment.quorum_healthy {
        return true;
    }
    if state.lease_is_current(now_unix_ms(), safety_margin_ms) {
        return false;
    }
    if let Err(error) = publisher.withdraw() {
        eprintln!("failed to withdraw the expired Operations assignment: {error}");
        return false;
    }
    state.assignment.quorum_healthy = false;
    state.assignment.voters_online = 0;
    state.observed_at_unix_ms = now_unix_ms();
    if let Err(error) = write_controller_state(controller_state_file, &state) {
        eprintln!("failed to withdraw local controller state: {error}");
        return false;
    }
    true
}

fn ensure_secure_state_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("invalid state path {}", path.display()))?;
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
    fn committed_record_rejects_candidate_assignment_mismatch() {
        let candidate = OperationsCandidate {
            schema: CONTROLLER_CANDIDATE_SCHEMA.to_owned(),
            node_id: "edge-london".to_owned(),
            region: "europe-west2".to_owned(),
            public_endpoint: "https://ops-london.example.com/mesh".to_owned(),
            snapshot_endpoint: "https://ops-london.example.com:19444/api/mesh".to_owned(),
            snapshot_address: "192.0.2.10:19444".parse().unwrap(),
        };
        let mut record = CommittedLeaderRecord {
            schema: COMMITTED_RECORD_SCHEMA.to_owned(),
            assignment: OperationsCollectorAssignment {
                schema_version: 1,
                authority: CONTROLLER_AUTHORITY.to_owned(),
                term: 7,
                fencing_generation: 7,
                leader_node_id: candidate.node_id.clone(),
                leader_region: candidate.region.clone(),
                quorum_healthy: true,
                voters_online: 3,
                voters_total: 3,
                committed_at_unix_ms: 1_000,
                lease_expires_unix_ms: 16_000,
                public_endpoint: candidate.public_endpoint.clone(),
            },
            candidate,
            leadership_acquired_unix_ms: 1_000,
        };
        assert!(record.validate().is_ok());
        record.assignment.leader_node_id = "edge-tokyo".to_owned();
        assert!(record.validate().is_err());
    }

    #[test]
    fn monotonic_proclaim_generation_recovers_after_withdrawal_and_allows_new_term() {
        use needletail::operations_assignment_publisher::OperationsPublicationOutcome;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "needletail-controller-agent-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        let assignment_file = dir.join("operations-collector.json");
        let policy = OperationsEntrypointPolicy::new(
            CONTROLLER_AUTHORITY.to_owned(),
            "ops.example.com".to_owned(),
            vec![
                "https://ops-london.example.com/mesh".to_owned(),
                "https://ops-tokyo.example.com/mesh".to_owned(),
            ],
            5_000,
            1_000,
            30_000,
        )
        .unwrap();
        let publisher = OperationsAssignmentPublisher::new(assignment_file, policy);

        let now = 2_000_000_u64;
        let term = 10_u64;
        let gen1 = term;
        let first = OperationsCollectorAssignment {
            schema_version: 1,
            authority: CONTROLLER_AUTHORITY.to_owned(),
            term,
            fencing_generation: gen1,
            leader_node_id: "edge-london".to_owned(),
            leader_region: "europe-west2".to_owned(),
            quorum_healthy: true,
            voters_online: 3,
            voters_total: 3,
            committed_at_unix_ms: now,
            lease_expires_unix_ms: now + 15_000,
            public_endpoint: "https://ops-london.example.com/mesh".to_owned(),
        };
        assert_eq!(
            publisher.publish_committed(&first, now).unwrap(),
            OperationsPublicationOutcome::Published
        );

        // Simulate >10s etcd disconnect causing local withdrawal.
        assert_eq!(
            publisher.withdraw().unwrap(),
            OperationsPublicationOutcome::Published
        );

        // Same leader proclaims again; fencing_generation advances from etcd revision.
        let gen2 = next_fencing_generation_after_proclaim(gen1, Some(11));
        assert_eq!(gen2, 11);
        let recovered = OperationsCollectorAssignment {
            fencing_generation: gen2,
            committed_at_unix_ms: now + 12_000,
            lease_expires_unix_ms: now + 27_000,
            ..first.clone()
        };
        assert_eq!(
            publisher
                .publish_committed(&recovered, now + 12_000)
                .unwrap(),
            OperationsPublicationOutcome::Published
        );

        // Fallback increments monotonically even without a response header revision.
        let gen3 = next_fencing_generation_after_proclaim(gen2, None);
        assert_eq!(gen3, 12);

        // A new leader wins at a strictly newer etcd revision > gen3.
        let new_term = 15_u64;
        let takeover = OperationsCollectorAssignment {
            term: new_term,
            fencing_generation: new_term,
            leader_node_id: "edge-tokyo".to_owned(),
            leader_region: "asia-northeast1".to_owned(),
            committed_at_unix_ms: now + 15_000,
            lease_expires_unix_ms: now + 30_000,
            public_endpoint: "https://ops-tokyo.example.com/mesh".to_owned(),
            ..recovered
        };
        assert_eq!(
            publisher
                .publish_committed(&takeover, now + 15_000)
                .unwrap(),
            OperationsPublicationOutcome::Published
        );

        fs::remove_dir_all(dir).unwrap();
    }
}
