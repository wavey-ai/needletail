#[cfg(target_arch = "wasm32")]
mod cloud_views;

#[cfg(target_arch = "wasm32")]
mod app {
    use crate::cloud_views::{
        create_cloud_session, refresh_cloud_session, AccountPage, DeployPage, KeysPage,
    };
    use gloo_net::http::Request;
    use gloo_timers::callback::{Interval, Timeout};
    use leptos::{mount::mount_to_body, prelude::*};
    use needletail_mission_control::{
        bounded_contrib_streams, bounded_edge_streams, bounded_edges, bounded_ingest_sessions,
        bounded_nodes, bounded_relay_nodes, build_observer_feeds,
        cloud::{cloud_ui_url_for_slug, is_status_page_mode},
        contributor_latency, effective_delivery, monotonic_rate_per_second, operational_activity,
        operational_alerts, state_tone, ContribStatus, DeliverySnapshot, DurationHistogram,
        EdgeNode, EdgeService, EventSource, IngestSession, ListenerStatus, MeshStatus,
        ObserverFeedDescriptor, ObserverFeedMetrics, ObserverInfo, ObserverPlayerSnapshot,
        OperationalEvent, OperationsCollectorStatus, ProtocolRuntime, PublicationSnapshot,
        RelayNodeSession, RouteLane, OPERATIONS_SNAPSHOT_SCHEMA,
    };
    use wasm_bindgen::{closure::Closure, prelude::wasm_bindgen, JsCast, JsValue};
    use wasm_bindgen_futures::spawn_local;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = syncGrid, catch)]
        fn js_observer_sync_grid(specs_json: &str, engine: &str) -> Result<(), JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = syncAbr, catch)]
        fn js_observer_sync_abr(video_id: &str, url: &str, engine: &str) -> Result<(), JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = setAbrLevel, catch)]
        fn js_observer_set_abr_level(level: i32) -> Result<(), JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = pollMetricsJson, catch)]
        fn js_observer_poll_metrics() -> Result<String, JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = resync, catch)]
        fn js_observer_resync(key: Option<&str>) -> Result<(), JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = toggleMute, catch)]
        fn js_observer_toggle_mute(key: &str) -> Result<(), JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = setPaused, catch)]
        fn js_observer_set_paused(paused: bool) -> Result<(), JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__ntObserver"], js_name = destroyAll, catch)]
        fn js_observer_destroy_all() -> Result<(), JsValue>;
    }

    const DEFAULT_EDGE_API: &str = "/api/mesh";
    const POLL_INTERVAL_MS: u32 = 5_000;
    const FETCH_TIMEOUT_MS: u32 = 4_000;
    const MAX_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024;
    const SNAPSHOT_STALE_AFTER_MS: u64 = 15_000;
    const SNAPSHOT_CLOCK_SKEW_MS: u64 = 2_000;
    const RATE_HISTORY_POINTS: usize = 72;

    pub fn run() {
        console_error_panic_hook::set_once();
        mount_to_body(App);
    }

    #[derive(Clone, Debug, Default)]
    struct FeedState {
        last_ok_unix_ms: Option<u64>,
        error: Option<String>,
        attempted: bool,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Page {
        #[default]
        Overview,
        Network,
        Streams,
        Ingest,
        Observer,
        Nodes,
        Routes,
        Performance,
        Activity,
        Deploy,
        Keys,
        Account,
    }

    impl Page {
        fn from_hash(hash: &str) -> Self {
            match hash.trim_start_matches('#').trim_matches('/') {
                "network" => Self::Network,
                "streams" => Self::Streams,
                "ingest" => Self::Ingest,
                "observer" => Self::Observer,
                "nodes" => Self::Nodes,
                "routes" => Self::Routes,
                "performance" => Self::Performance,
                "activity" => Self::Activity,
                "deploy" => Self::Deploy,
                "keys" => Self::Keys,
                "account" => Self::Account,
                _ => Self::Overview,
            }
        }

        fn slug(self) -> &'static str {
            match self {
                Self::Overview => "overview",
                Self::Network => "network",
                Self::Streams => "streams",
                Self::Ingest => "ingest",
                Self::Observer => "observer",
                Self::Nodes => "nodes",
                Self::Routes => "routes",
                Self::Performance => "performance",
                Self::Activity => "activity",
                Self::Deploy => "deploy",
                Self::Keys => "keys",
                Self::Account => "account",
            }
        }

        fn title(self) -> &'static str {
            match self {
                Self::Overview => "Overview",
                Self::Network => "Network map",
                Self::Streams => "Streams",
                Self::Ingest => "Contributor ingest",
                Self::Observer => "RIST / SRT Observer",
                Self::Nodes => "Nodes and edges",
                Self::Routes => "Routes",
                Self::Performance => "Performance",
                Self::Activity => "Alerts and activity",
                Self::Deploy => "Provision & clouds",
                Self::Keys => "API keys & access",
                Self::Account => "Account & billing",
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct TrafficRates {
        at_unix_ms: u64,
        input_bps: Option<f64>,
        relay_bps: Option<f64>,
        delivery_bps: Option<f64>,
        objects_per_second: Option<f64>,
    }

    #[derive(Clone, Copy, Debug)]
    struct ContribCounters {
        at_unix_ms: u64,
        input_bytes: u64,
        relay_bytes: u64,
    }

    #[derive(Clone, Copy, Debug)]
    struct EdgeCounters {
        at_unix_ms: u64,
        delivery_bytes: u64,
        decoded_objects: u64,
    }

    impl FeedState {
        fn ok(snapshot_unix_ms: u64) -> Self {
            Self {
                last_ok_unix_ms: (snapshot_unix_ms > 0).then_some(snapshot_unix_ms),
                error: None,
                attempted: true,
            }
        }

        fn error(message: String, previous: &Self) -> Self {
            Self {
                last_ok_unix_ms: previous.last_ok_unix_ms,
                error: Some(message),
                attempted: true,
            }
        }

        fn label(&self) -> &'static str {
            if !self.attempted {
                "opening"
            } else if self.error.is_some() && self.last_ok_unix_ms.is_none() {
                "unavailable"
            } else if self
                .last_ok_unix_ms
                .and_then(snapshot_age_ms)
                .is_some_and(|age| age <= SNAPSHOT_STALE_AFTER_MS)
                && self.error.is_none()
            {
                "live"
            } else {
                "stale"
            }
        }

        fn tone(&self) -> &'static str {
            if self.error.is_some() && self.last_ok_unix_ms.is_none() {
                "error"
            } else if self.label() == "live" {
                "healthy"
            } else {
                "warn"
            }
        }

        fn detail(&self) -> String {
            if !self.attempted {
                return "opening telemetry feed".to_owned();
            }
            if let Some(error) = &self.error {
                return self
                    .last_ok_unix_ms
                    .map(|last| {
                        format!(
                            "last snapshot {}; request failed: {error}",
                            snapshot_age_ms(last)
                                .map(format_age)
                                .unwrap_or_else(|| "with an invalid timestamp".to_owned())
                        )
                    })
                    .unwrap_or_else(|| error.clone());
            }
            self.last_ok_unix_ms
                .map(|last| {
                    snapshot_age_ms(last)
                        .map(|age| format!("snapshot {}", format_age(age)))
                        .unwrap_or_else(|| "snapshot timestamp invalid".to_owned())
                })
                .unwrap_or_else(|| "snapshot timestamp unavailable".to_owned())
        }

        fn compact_label(&self) -> String {
            self.last_ok_unix_ms
                .and_then(snapshot_age_ms)
                .map(|age| format!("Snapshot {} · {}", self.label(), format_age(age)))
                .unwrap_or_else(|| format!("Snapshot {}", self.label()))
        }
    }

    #[component]
    fn App() -> impl IntoView {
        let read_only_status = web_sys::window()
            .map(|w| {
                let host = w.location().hostname().unwrap_or_default();
                let search = w.location().search().unwrap_or_default();
                is_status_page_mode(&host, &search)
            })
            .unwrap_or(false);
        let initial_page = {
            let p = current_page();
            if read_only_status && matches!(p, Page::Deploy | Page::Keys | Page::Account) {
                Page::Overview
            } else {
                p
            }
        };
        let (page, set_page) = signal(initial_page);
        let (edge, set_edge) = signal(None::<MeshStatus>);
        let (contrib, set_contrib) = signal(None::<ContribStatus>);
        let (fleet_feed, set_fleet_feed) = signal(FeedState::default());
        let (fetch_in_flight, set_fetch_in_flight) = signal(false);
        let (polling_paused, set_polling_paused) = signal(false);
        let (contrib_counters, set_contrib_counters) = signal(None::<ContribCounters>);
        let (edge_counters, set_edge_counters) = signal(None::<EdgeCounters>);
        let (rates, set_rates) = signal(TrafficRates::default());
        let (rate_history, set_rate_history) = signal(Vec::<TrafficRates>::new());
        let cloud_session = create_cloud_session();
        if !read_only_status {
            refresh_cloud_session(cloud_session);
        }

        if let Some(window) = web_sys::window() {
            let on_hash_change = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
                let next = current_page();
                set_page.set(
                    if read_only_status && matches!(next, Page::Deploy | Page::Keys | Page::Account) {
                        Page::Overview
                    } else {
                        next
                    },
                );
            });
            window.set_onhashchange(Some(on_hash_change.as_ref().unchecked_ref()));
            on_hash_change.forget();
        }

        let refresh = move || {
            if !fetch_in_flight.get_untracked() {
                set_fetch_in_flight.set(true);
                spawn_local(async move {
                    match fetch_mesh_snapshot(DEFAULT_EDGE_API).await {
                        Ok(snapshot) => {
                            let snapshot_unix_ms = snapshot.updated_unix_ms;
                            let sampled_at_unix_ms = now_unix_ms();
                            let next_edge = edge_counter_sample(&snapshot, sampled_at_unix_ms);
                            let previous_edge = edge_counters.get_untracked();
                            let embedded_contrib = snapshot.contributor.clone();
                            let next_contrib = embedded_contrib
                                .as_ref()
                                .map(|status| contrib_counter_sample(status, sampled_at_unix_ms));
                            let previous_contrib = contrib_counters.get_untracked();

                            let mut next_rates = rates.get_untracked();
                            next_rates.at_unix_ms = sampled_at_unix_ms;
                            let mut any_delta = false;
                            if let Some(v) = previous_edge.and_then(|previous| {
                                monotonic_rate_per_second(
                                    previous.delivery_bytes,
                                    next_edge.delivery_bytes,
                                    sampled_at_unix_ms.saturating_sub(previous.at_unix_ms),
                                )
                                .map(|rate| rate * 8.0)
                            }) {
                                next_rates.delivery_bps = Some(v);
                                any_delta = true;
                            }
                            if let Some(v) = previous_edge.and_then(|previous| {
                                monotonic_rate_per_second(
                                    previous.decoded_objects,
                                    next_edge.decoded_objects,
                                    sampled_at_unix_ms.saturating_sub(previous.at_unix_ms),
                                )
                            }) {
                                next_rates.objects_per_second = Some(v);
                                any_delta = true;
                            }
                            if let Some(v) = previous_contrib.zip(next_contrib).and_then(
                                |(previous, current)| {
                                    monotonic_rate_per_second(
                                        previous.input_bytes,
                                        current.input_bytes,
                                        sampled_at_unix_ms.saturating_sub(previous.at_unix_ms),
                                    )
                                    .map(|rate| rate * 8.0)
                                },
                            ) {
                                next_rates.input_bps = Some(v);
                                any_delta = true;
                            }
                            if let Some(v) = previous_contrib.zip(next_contrib).and_then(
                                |(previous, current)| {
                                    monotonic_rate_per_second(
                                        previous.relay_bytes,
                                        current.relay_bytes,
                                        sampled_at_unix_ms.saturating_sub(previous.at_unix_ms),
                                    )
                                    .map(|rate| rate * 8.0)
                                },
                            ) {
                                next_rates.relay_bps = Some(v);
                                any_delta = true;
                            }

                            set_rates.set(next_rates);
                            if any_delta {
                                set_rate_history
                                    .update(|history| record_rate_history(history, next_rates));
                            }
                            set_edge_counters.set(Some(next_edge));
                            set_contrib_counters.set(next_contrib);
                            set_contrib.set(embedded_contrib);
                            set_edge.set(Some(snapshot));
                            set_fleet_feed.set(FeedState::ok(snapshot_unix_ms));
                        }
                        Err(error) => {
                            set_fleet_feed.update(|state| *state = FeedState::error(error, state));
                        }
                    }
                    set_fetch_in_flight.set(false);
                });
            }
        };

        refresh();
        Interval::new(POLL_INTERVAL_MS, move || {
            if document_is_visible() && !polling_paused.get_untracked() {
                refresh();
            }
        })
        .forget();

        let node_count_badge = move || {
            edge.get()
                .map(|status| status.nodes.len().to_string())
                .unwrap_or_default()
        };
        let stream_count_badge = move || {
            edge.get()
                .map(|status| status.aggregate.active_streams.to_string())
                .unwrap_or_default()
        };
        let route_count_badge = move || {
            let count = route_rows(edge.get().as_ref()).len();
            if count > 0 {
                count.to_string()
            } else {
                String::new()
            }
        };
        let alert_count = move || actionable_alert_count(contrib.get().as_ref(), edge.get().as_ref());
        let alert_badge_text = move || {
            let count = alert_count();
            if edge.get().is_some() {
                count.to_string()
            } else {
                String::new()
            }
        };
        let alert_badge_tone = move || {
            if alert_count() > 0 {
                "error"
            } else {
                "healthy"
            }
        };
        let active_codec_pill = move || {
            contrib.get().map(|status| {
                let fmp4 = &status.runtime.fmp4;
                codec_summary(
                    &fmp4.video_codec,
                    fmp4.video_width,
                    fmp4.video_height,
                    &fmp4.audio_codec,
                )
            })
        };
        let active_nodes_pill = move || {
            edge.get().map(|status| format!("{} nodes", status.nodes.len()))
        };
        let active_readers_pill = move || {
            edge.get().map(|status| {
                let readers: u64 = status
                    .edge_services
                    .iter()
                    .map(|service| service.active_readers)
                    .sum();
                format!("{readers} readers")
            })
        };

        view! {
            <div class="app-shell">
                <aside class="sidebar">
                    <a
                        class="brand-lockup"
                        href="#overview"
                        aria-label="Needletail overview"
                        on:click=move |_| set_page.set(Page::Overview)
                    >
                        <img
                            class="brand-bird"
                            src="/needletail-mark-128.png"
                            srcset="/needletail-mark-128.png 1x, /needletail-mark-256.png 2x"
                            width="38"
                            height="38"
                            alt=""
                        />
                        <div class="brand-copy">
                            <span class="brand-name">"NEEDLETAIL"</span>
                            <span class="brand-sub">{if read_only_status { "LIVE STATUS" } else { "OPERATIONS" }}</span>
                        </div>
                    </a>

                    <nav class="primary-nav" aria-label="Operations views">
                        <span class="nav-section-label">"COMMAND"</span>
                        <NavItem target=Page::Overview current=page set_current=set_page badge=|| String::new() badge_tone=|| "" />
                        <NavItem target=Page::Network current=page set_current=set_page badge=node_count_badge badge_tone=|| "" />
                        <span class="nav-section-label">"MEDIA"</span>
                        <NavItem target=Page::Streams current=page set_current=set_page badge=stream_count_badge badge_tone=|| "" />
                        <NavItem target=Page::Ingest current=page set_current=set_page badge=|| String::new() badge_tone=|| "" />
                        <NavItem
                            target=Page::Observer
                            current=page
                            set_current=set_page
                            badge=move || {
                                contrib
                                    .get()
                                    .and_then(|c| c.transcoder)
                                    .filter(|tc| tc.enabled && !tc.renditions.is_empty())
                                    .map(|tc| format!("{}v", tc.renditions.len()))
                                    .unwrap_or_default()
                            }
                            badge_tone=|| ""
                        />
                        <span class="nav-section-label">"INFRASTRUCTURE"</span>
                        <NavItem target=Page::Nodes current=page set_current=set_page badge=node_count_badge badge_tone=|| "" />
                        <NavItem target=Page::Routes current=page set_current=set_page badge=route_count_badge badge_tone=|| "" />
                        <span class="nav-section-label">"TELEMETRY"</span>
                        <NavItem target=Page::Performance current=page set_current=set_page badge=|| String::new() badge_tone=|| "" />
                        <NavItem target=Page::Activity current=page set_current=set_page badge=alert_badge_text badge_tone=alert_badge_tone />
                        {(!read_only_status).then(|| view! {
                            <span class="nav-section-label">"CLOUD CONTROL"</span>
                            <NavItem
                                target=Page::Deploy
                                current=page
                                set_current=set_page
                                badge=move || {
                                    let n = cloud_session.clouds.get().len();
                                    if n > 0 { n.to_string() } else { String::new() }
                                }
                                badge_tone=|| ""
                            />
                            <NavItem
                                target=Page::Keys
                                current=page
                                set_current=set_page
                                badge=move || {
                                    let n = cloud_session.keys.get().iter().filter(|k| k.revoked_at.is_none()).count();
                                    if n > 0 { n.to_string() } else { String::new() }
                                }
                                badge_tone=|| ""
                            />
                            <NavItem
                                target=Page::Account
                                current=page
                                set_current=set_page
                                badge=move || {
                                    if cloud_session.me.get().is_some() { "on".to_owned() } else { String::new() }
                                }
                                badge_tone=move || if cloud_session.me.get().is_some() { "healthy" } else { "" }
                            />
                        })}
                    </nav>

                    <div class="sidebar-feeds">
                        {(!read_only_status).then(|| view! {
                            <a
                                class="dashboard-switch-link"
                                href=move || cloud_ui_url_for_slug(&cloud_session.cloud_ui_base.get(), page.get().slug())
                                title="Switch to the Wavey Cloud React dashboard"
                            >
                                <span>"Wavey Cloud UI"</span>
                                <span class="mono">"↗"</span>
                            </a>
                        })}
                        <FeedChip label="Global snapshot" state=fleet_feed />
                        <div class="sidebar-meta">
                            <span>"needletail.v1"</span>
                            <span>{move || edge.get().and_then(|s| s.orchestration.collector.term).map(|t| format!("term {t}")).unwrap_or_else(|| "quorum —".to_owned())}</span>
                        </div>
                    </div>
                </aside>

                <div class="workspace">
                    <header class="workspace-bar">
                        <div class="page-identity">
                            <span class="page-identity-kicker">"NEEDLETAIL OPS"</span>
                            <h1>{move || page.get().title()}</h1>
                            <div class="command-pills">
                                {move || active_codec_pill().map(|label| view! { <span class="cmd-pill accent">{label}</span> })}
                                {move || active_nodes_pill().map(|label| view! { <span class="cmd-pill">{label}</span> })}
                                {move || active_readers_pill().map(|label| view! { <span class="cmd-pill">{label}</span> })}
                            </div>
                        </div>
                        <div class="workspace-actions">
                            <span
                                class=move || format!("cadence {}", fleet_feed.get().tone())
                                title=move || fleet_feed.get().detail()
                                aria-live="polite"
                            >
                                <i></i><span>{move || fleet_feed.get().compact_label()}</span>
                            </span>
                            {(!read_only_status).then(|| view! {
                                <a
                                    class="action-button"
                                    href=move || cloud_ui_url_for_slug(&cloud_session.cloud_ui_base.get(), page.get().slug())
                                    title="Switch to the Wavey Cloud React dashboard"
                                >
                                    "Wavey Cloud UI ↗"
                                </a>
                            })}
                            <button
                                class=move || if polling_paused.get() { "action-button paused" } else { "action-button" }
                                on:click=move |_| set_polling_paused.update(|paused| *paused = !*paused)
                            >
                                {move || if polling_paused.get() { "Paused" } else { "Live · 5s" }}
                            </button>
                            <button class="refresh-button" on:click=move |_| refresh()>"Refresh"</button>
                        </div>
                    </header>

                    <main class="page-stage">
                        {move || match page.get() {
                            Page::Overview => view! {
                                <OverviewPage contrib edge rates rate_history set_page />
                            }.into_any(),
                            Page::Network => view! {
                                <NetworkPage edge rates />
                            }.into_any(),
                            Page::Streams => view! {
                                <StreamsPage contrib edge />
                            }.into_any(),
                            Page::Ingest => view! {
                                <IngestPage contrib />
                            }.into_any(),
                            Page::Observer => view! {
                                <ObserverPage contrib edge on_refresh=Callback::new(move |_| refresh()) />
                            }.into_any(),
                            Page::Nodes => view! {
                                <NodesPage edge />
                            }.into_any(),
                            Page::Routes => view! {
                                <RoutesPage contrib edge />
                            }.into_any(),
                            Page::Performance => view! {
                                <PerformancePage contrib edge rates rate_history />
                            }.into_any(),
                            Page::Activity => view! {
                                <ActivityPage contrib edge />
                            }.into_any(),
                            Page::Deploy => view! {
                                <DeployPage session=cloud_session />
                            }.into_any(),
                            Page::Keys => view! {
                                <KeysPage session=cloud_session />
                            }.into_any(),
                            Page::Account => view! {
                                <AccountPage session=cloud_session />
                            }.into_any(),
                        }}
                    </main>
                </div>
            </div>
        }
    }

    #[component]
    fn NavIcon(target: Page) -> impl IntoView {
        let d = match target {
            Page::Overview => "M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z",
            Page::Network => "M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zm0 0c3 3 3 17 0 20m0-20C9 5 9 19 12 22M2.5 12h19",
            Page::Streams => "M4 6a12 12 0 0 1 16 0M7 10a8 8 0 0 1 10 0M10 14a4 4 0 0 1 4 0M12 18h.01",
            Page::Ingest => "M12 3v12m0 0-4-4m4 4 4-4M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2",
            Page::Observer => "M2 5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5zm8 15h4m-2-2v2M10 8.5l5 2.5-5 2.5v-5z",
            Page::Nodes => "M4 5h16v5H4zM4 14h16v5H4zM7 7.5h.01M7 16.5h.01",
            Page::Routes => "M6 6h.01M18 6h.01M18 18h.01M6 6l6 6 6-6M12 12l6 6",
            Page::Performance => "M3 17l5-6 4 3 6-8 3 4",
            Page::Activity => "M12 9v4m0 4h.01M10.3 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z",
            Page::Deploy => "M6.5 19a4.5 4.5 0 0 1-.42-8.98 6 6 0 0 1 11.73-1.4A4.5 4.5 0 0 1 18.5 19H6.5z",
            Page::Keys => "M21 2l-2 2m-7.61 7.61a5.5 5.5 0 1 1-7.78 7.78 5.5 5.5 0 0 1 7.78-7.78zm0 0L15.5 7.5m0 0l3 3L22 7l-3-3m-3.5 3.5L19 4",
            Page::Account => "M20 21v-2a4 4 0 0 0-4-4H8a4 4 0 0 0-4 4v2M12 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8z",
        };
        view! {
            <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d=d />
            </svg>
        }
    }

    #[component]
    fn NavItem<B, T>(
        target: Page,
        current: ReadSignal<Page>,
        set_current: WriteSignal<Page>,
        badge: B,
        badge_tone: T,
    ) -> impl IntoView
    where
        B: Fn() -> String + Clone + Send + Sync + 'static,
        T: Fn() -> &'static str + Clone + Send + Sync + 'static,
    {
        let badge = StoredValue::new(badge);
        let badge_tone = StoredValue::new(badge_tone);
        view! {
            <a
                href=format!("#{}", target.slug())
                class=move || (current.get() == target).then_some("active")
                aria-current=move || (current.get() == target).then_some("page")
                on:click=move |_| set_current.set(target)
            >
                <NavIcon target />
                <span class="nav-label">{target.title()}</span>
                {move || {
                    let text = badge.get_value()();
                    let tone = badge_tone.get_value()();
                    (!text.is_empty()).then(|| view! {
                        <span class=format!("nav-badge {tone}")>{text}</span>
                    })
                }}
            </a>
        }
    }

    #[component]
    fn OverviewPage(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
        rates: ReadSignal<TrafficRates>,
        rate_history: ReadSignal<Vec<TrafficRates>>,
        set_page: WriteSignal<Page>,
    ) -> impl IntoView {
        view! {
            <div class="page-view overview-page">
                <CollectorStatusBar edge />
                <section class="section-block">
                    <SectionHeading kicker="CURRENT STATUS" title="Delivery health & RaptorQ resilience" detail="Ingest, dual-parent fabric, deadline budget, and erasure recovery" />
                    <div class="hero-grid">
                        <ServiceHealth contrib edge />
                        <RouteAssignmentSummary edge />
                        <DeadlineHealth contrib edge />
                        <RaptorHealthCard contrib edge />
                    </div>
                </section>
                <ThroughputPanel rates rate_history />
                <section class="section-block">
                    <SectionHeading kicker="SIGNAL PIPELINE" title="Live media path" detail="Contribution → primary source & warm-secondary repair → playback edge" />
                    <div class="lane-flow">
                        <IngestLane contrib />
                        <div class="parallel-lanes">
                            <SourceLane contrib />
                            <RepairLane contrib />
                        </div>
                        <EdgeLane edge />
                    </div>
                </section>
                <div class="overview-lower-grid">
                    <OverviewMiniMap edge set_page />
                    <div class="page-view">
                        <PublicationPanel contrib edge />
                        <StreamSummary contrib edge />
                    </div>
                </div>
            </div>
        }
    }

    #[component]
    fn RaptorHealthCard(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        let overhead_pct = move || {
            contrib
                .get()
                .and_then(|s| s.runtime.relay_session.repair_overhead_percent())
        };
        view! {
            <article class="hero-card fec">
                <p class="card-label">"RaptorQ FEC recovery"</p>
                <div class="hero-value">
                    <strong>{move || edge.get().map(|s| format!("{} decoded", s.relay_session.decoded_objects)).unwrap_or_else(|| "—".to_owned())}</strong>
                </div>
                <div class="hero-meter pink">
                    <i style=move || format!("width:{:.1}%", overhead_pct().unwrap_or(0.0).clamp(4.0, 100.0))></i>
                </div>
                <div class="detail-list">
                    <div class="detail-row">
                        <span>"FEC-recovered objects"</span>
                        <b>{move || edge.get().map(|s| s.relay_session.fec_recovered_objects.to_string()).unwrap_or_else(|| "—".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Reconstructed symbols"</span>
                        <b>{move || edge.get().map(|s| s.relay_session.fec_recovered_source_symbols.to_string()).unwrap_or_else(|| "—".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Repair overhead"</span>
                        <b>{move || overhead_pct().map(|v| format!("{v:.1}%")).unwrap_or_else(|| "—".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Failover controller"</span>
                        <b>{move || edge.get().filter(|s| s.relay_session.failover_controller_enabled > 0).map(|s| nonempty_owned(s.relay_session.failover_controller_state, "armed")).unwrap_or_else(|| "standby".to_owned())}</b>
                    </div>
                </div>
            </article>
        }
    }

    #[component]
    fn OverviewMiniMap(
        edge: ReadSignal<Option<MeshStatus>>,
        set_page: WriteSignal<Page>,
    ) -> impl IntoView {
        view! {
            <section class="data-panel">
                <header class="panel-title">
                    <h3>"Global topology snapshot"</h3>
                    <a
                        href="#network"
                        style="color:var(--cyan);font:700 11px/1 var(--mono);text-decoration:none"
                        on:click=move |_| set_page.set(Page::Network)
                    >"Open full map →"</a>
                </header>
                <div class="world-map mini-map" aria-label="Global Needletail mesh topology preview">
                    <div class="world-map-stage">
                        <img src="/world-map.png" alt="" aria-hidden="true" />
                        <div class="map-graticule" aria-hidden="true"></div>
                        <svg class="network-links" viewBox="0 0 1000 500" preserveAspectRatio="none" aria-hidden="true">
                            <For
                                each=move || edge.get().map(|status| network_links(&status)).unwrap_or_default()
                                key=|link| format!("mini:{}", link.key)
                                children=move |link| {
                                    view! {
                                        <path
                                            class=format!("network-link {} {}", link.tone, link_role_class(&link.role))
                                            d=link.path.clone()
                                        />
                                    }
                                }
                            />
                        </svg>
                        <For
                            each=move || edge.get().map(|status| map_clusters(&status)).unwrap_or_default()
                            key=|cluster| format!("mini:{}", cluster.key)
                            children=move |cluster| {
                                let representative = cluster.nodes[0].clone();
                                let location = node_location_label(&representative);
                                let tone = edge.get().map(|status| cluster_health_tone(&status, &cluster)).unwrap_or("warn");
                                let is_collector = edge.get().is_some_and(|status| {
                                    verified_collector_node_id(&status.orchestration.collector, status.updated_unix_ms)
                                        .is_some_and(|leader| cluster.nodes.iter().any(|node| node.node_id == leader))
                                });
                                view! {
                                    <button
                                        class=format!("map-node {tone} {}", if is_collector { "collector" } else { "" })
                                        style=format!("left:{:.3}%;top:{:.3}%", cluster.left, cluster.top)
                                        on:click=move |_| set_page.set(Page::Network)
                                    >
                                        <i></i><span>{location}</span>
                                    </button>
                                }
                            }
                        />
                    </div>
                </div>
                <div class="map-legend">
                    <span class="primary-line-dot"><i></i>"Primary source"</span>
                    <span class="repair-line-dot"><i></i>"Warm secondary repair"</span>
                    <span class="selected"><i></i>"Elected collector"</span>
                    <span class="healthy"><i></i>"Healthy node"</span>
                </div>
            </section>
        }
    }

    #[component]
    fn NetworkPage(
        edge: ReadSignal<Option<MeshStatus>>,
        rates: ReadSignal<TrafficRates>,
    ) -> impl IntoView {
        view! {
            <div class="page-view">
                <CollectorStatusBar edge />
                <section class="section-block">
                    <SectionHeading kicker="DEPLOYMENT" title="Network map" detail="Live global dual-parent topology and per-hop link telemetry" />
                    <NetworkMap edge rates />
                </section>
                <RelayFabricTable edge />
            </div>
        }
    }

    #[component]
    fn StreamsPage(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <div class="page-view">
                <div class="split-grid publication-split">
                    <PublicationPanel contrib edge />
                    <StreamSummary contrib edge />
                </div>
                <ContributorStreams contrib />
                <EdgeStreams edge />
            </div>
        }
    }

    #[component]
    fn IngestPage(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <div class="page-view">
                <ContributorSummary contrib />
                <ListenerTable contrib />
                <IngestSessionTable contrib />
            </div>
        }
    }

    #[component]
    fn NodesPage(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <div class="page-view">
                <CollectorStatusBar edge />
                <FleetSummary edge />
                <NodeTable edge />
                <EdgeServiceTable edge />
            </div>
        }
    }

    #[component]
    fn RoutesPage(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <div class="page-view">
                <RouteAssignmentPanel contrib edge />
                <RouteTable edge />
                <RelayFabricTable edge />
            </div>
        }
    }

    #[component]
    fn PerformancePage(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
        rates: ReadSignal<TrafficRates>,
        rate_history: ReadSignal<Vec<TrafficRates>>,
    ) -> impl IntoView {
        view! {
            <div class="page-view">
                <ThroughputPanel rates rate_history />
                <RaptorSummary contrib edge />
                <LatencyPanel contrib edge />
                <TelemetryTransportPanel edge />
            </div>
        }
    }

    #[component]
    fn ActivityPage(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <div class="page-view">
                <AlertActivity contrib edge />
                <AwaitedTelemetry contrib edge />
            </div>
        }
    }

    #[component]
    fn FeedChip(label: &'static str, state: ReadSignal<FeedState>) -> impl IntoView {
        view! {
            <div class=move || format!("feed-chip {}", state.get().tone())>
                <i></i>
                <div>
                    <span>{label}</span>
                    <strong>{move || state.get().label()}</strong>
                </div>
                <small>{move || state.get().detail()}</small>
            </div>
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum RateMetric {
        Input,
        Relay,
        Delivery,
        Objects,
    }

    impl RateMetric {
        fn value(self, rates: &TrafficRates) -> Option<f64> {
            match self {
                Self::Input => rates.input_bps,
                Self::Relay => rates.relay_bps,
                Self::Delivery => rates.delivery_bps,
                Self::Objects => rates.objects_per_second,
            }
        }

        fn tone_class(self) -> &'static str {
            match self {
                Self::Input => "tone-cyan",
                Self::Relay => "tone-pink",
                Self::Delivery => "tone-green",
                Self::Objects => "tone-indigo",
            }
        }
    }

    #[component]
    fn ThroughputPanel(
        rates: ReadSignal<TrafficRates>,
        rate_history: ReadSignal<Vec<TrafficRates>>,
    ) -> impl IntoView {
        view! {
            <section class="section-block throughput-section">
                <SectionHeading kicker="LIVE RATES" title="Throughput" detail="Five-second monotonic counter deltas · up to 6 min history" />
                <div class="throughput-grid">
                    <RateCard label="Contribution input" metric=RateMetric::Input rates rate_history unit="bit/s" />
                    <RateCard label="Mesh relay output" metric=RateMetric::Relay rates rate_history unit="bit/s" />
                    <RateCard label="Edge delivery" metric=RateMetric::Delivery rates rate_history unit="bit/s" />
                    <RateCard label="Decoded objects" metric=RateMetric::Objects rates rate_history unit="objects/s" />
                </div>
            </section>
        }
    }

    #[component]
    fn RateCard(
        label: &'static str,
        metric: RateMetric,
        rates: ReadSignal<TrafficRates>,
        rate_history: ReadSignal<Vec<TrafficRates>>,
        unit: &'static str,
    ) -> impl IntoView {
        let peak_label = move || {
            let max = rate_history
                .get()
                .iter()
                .filter_map(|sample| metric.value(sample))
                .filter(|v| v.is_finite() && *v >= 0.0)
                .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |prev| prev.max(v))));
            max.map(|v| format!("peak {}", format_rate(metric, Some(v))))
                .unwrap_or_else(|| "awaiting delta".to_owned())
        };
        view! {
            <article class=format!("rate-card {}", metric.tone_class())>
                <div class="rate-card-heading">
                    <span>{label}</span>
                    <small>{unit}</small>
                </div>
                <strong>{move || format_rate(metric, metric.value(&rates.get()))}</strong>
                <Sparkline metric history=rate_history />
                <div class="rate-foot">
                    <span>{move || format!("{} samples", rate_history.get().len())}</span>
                    <b>{peak_label}</b>
                </div>
            </article>
        }
    }

    #[component]
    fn Sparkline(metric: RateMetric, history: ReadSignal<Vec<TrafficRates>>) -> impl IntoView {
        view! {
            <svg class="sparkline" viewBox="0 0 240 56" preserveAspectRatio="none" aria-hidden="true">
                <path class="sparkline-grid" d="M0 14 H240 M0 32 H240"></path>
                <path class="sparkline-baseline" d="M0 54 H240"></path>
                <path class="sparkline-area" d=move || sparkline_area_path(&history.get(), metric)></path>
                <path class="sparkline-path" d=move || sparkline_path(&history.get(), metric)></path>
                {move || sparkline_last_point(&history.get(), metric).map(|(x, y)| view! {
                    <circle class="sparkline-dot" cx=format!("{x:.2}") cy=format!("{y:.2}") r="3.2" />
                })}
            </svg>
        }
    }

    #[component]
    fn CollectorStatusBar(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        let collector = move || {
            edge.get()
                .map(|status| status.orchestration.collector)
                .unwrap_or_default()
        };
        let snapshot_unix_ms = move || {
            edge.get()
                .map(|status| status.updated_unix_ms)
                .unwrap_or_default()
        };
        let lease_pct = move || {
            effective_collector_lease_ms(&collector(), snapshot_unix_ms())
                .map(|ms| ((ms as f64 / needletail_mission_control::MAX_OPERATIONS_LEASE_MS as f64) * 100.0).clamp(4.0, 100.0))
                .unwrap_or(0.0)
        };
        view! {
            <section class=move || format!("collector-status {}", collector_tone(&collector(), snapshot_unix_ms()))>
                <div class="collector-identity">
                    <span class=move || format!("state-mark {}", collector_tone(&collector(), snapshot_unix_ms()))></span>
                    <div>
                        <p>"GLOBAL TELEMETRY QUORUM"</p>
                        <strong>{move || collector_state_label(&collector(), snapshot_unix_ms())}</strong>
                        <small>{move || collector_detail(&collector())}</small>
                    </div>
                </div>
                <div class="collector-fact">
                    <span>"Collector"</span>
                    <b>{move || verified_collector_node_id(&collector(), snapshot_unix_ms()).unwrap_or_else(|| "unavailable".to_owned())}</b>
                </div>
                <div class="collector-fact">
                    <span>"Term / generation"</span>
                    <b>{move || format!("{} / {}", optional_u64(collector().term), optional_u64(collector().fencing_generation))}</b>
                </div>
                <div class="collector-fact">
                    <span>"Quorum"</span>
                    <b>{move || format_collector_quorum(&collector())}</b>
                </div>
                <div class="collector-fact">
                    <span>"Lease remaining"</span>
                    <b>{move || effective_collector_lease_ms(&collector(), snapshot_unix_ms()).map(format_age_ms).unwrap_or_else(|| "unreported".to_owned())}</b>
                    <div class="lease-bar"><i style=move || format!("width:{:.1}%", lease_pct())></i></div>
                </div>
                <div class="collector-fact">
                    <span>"Fleet snapshots"</span>
                    <b>{move || format_global_snapshot_freshness(edge.get().as_ref())}</b>
                </div>
            </section>
        }
    }

    #[derive(Clone, Debug)]
    struct NetworkLink {
        key: String,
        from: EdgeNode,
        to: EdgeNode,
        role: String,
        state: String,
        tone: &'static str,
        throughput_bps: Option<u64>,
        rtt_us: Option<u64>,
        rtt_ms: Option<f64>,
        jitter_ms: Option<f64>,
        loss_percent: Option<f64>,
        sample_count: u64,
        observed_unix_ms: u64,
        reporting: String,
        generation: Option<u64>,
        path: String,
    }

    #[derive(Clone, Debug)]
    struct MapCluster {
        key: String,
        nodes: Vec<EdgeNode>,
        left: f64,
        top: f64,
    }

    #[derive(Clone, Copy, Debug)]
    struct CloudRegionLocation {
        label: &'static str,
        provider: &'static str,
        latitude: f64,
        longitude: f64,
    }

    #[component]
    fn NetworkMap(
        edge: ReadSignal<Option<MeshStatus>>,
        rates: ReadSignal<TrafficRates>,
    ) -> impl IntoView {
        let (selected_node, set_selected_node) = signal(None::<String>);
        let (lane_filter, set_lane_filter) = signal("all");
        let (map_zoom, set_map_zoom) = signal(1.0_f64);
        let (map_pan_x, set_map_pan_x) = signal(0.0_f64);
        let (map_pan_y, set_map_pan_y) = signal(0.0_f64);
        let (drag_start, set_drag_start) = signal(None::<(f64, f64, f64, f64)>);

        let filtered_links = move || {
            let filter = lane_filter.get();
            edge.get()
                .map(|status| {
                    network_links(&status)
                        .into_iter()
                        .filter(|link| match filter {
                            "primary" => link_role_class(&link.role) == "primary",
                            "repair" => link_role_class(&link.role) == "warm",
                            _ => true,
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };

        view! {
            <div class="network-tool">
                <div class="network-toolbar">
                    <div class="network-summary">
                        <strong>{move || edge.get().map(|status| format_map_node_scale(&status)).unwrap_or_else(|| "0 / 0".to_owned())}</strong>
                        <span>"nodes mapped"</span>
                        <strong>{move || format!("{}", filtered_links().len())}</strong>
                        <span>"links shown"</span>
                        <strong>{move || format_rate(RateMetric::Delivery, rates.get().delivery_bps)}</strong>
                        <span>"delivery"</span>
                        <strong class="collector-summary">{move || edge.get()
                            .and_then(|status| verified_collector_location(&status))
                            .unwrap_or_else(|| "unreported".to_owned())}</strong>
                        <span>"collector"</span>
                    </div>
                    <div class="filter-pills" role="group" aria-label="Filter topology lanes">
                        <button
                            class=move || if lane_filter.get() == "all" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_lane_filter.set("all")
                        >"All lanes"</button>
                        <button
                            class=move || if lane_filter.get() == "primary" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_lane_filter.set("primary")
                        >"Primary"</button>
                        <button
                            class=move || if lane_filter.get() == "repair" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_lane_filter.set("repair")
                        >"Warm repair"</button>
                    </div>
                    <div class="map-legend" aria-label="Map status legend">
                        <span class="primary-line-dot"><i></i>"Primary"</span>
                        <span class="repair-line-dot"><i></i>"Warm repair"</span>
                        <span class="selected"><i></i>"Collector"</span>
                        <span class="healthy"><i></i>"Healthy"</span>
                        <span class="warn"><i></i>"Degraded"</span>
                        <span class="error"><i></i>"Unavailable"</span>
                    </div>
                </div>
                <div class="network-map-layout">
                    <div
                        class=move || if drag_start.get().is_some() { "world-map dragging" } else { "world-map" }
                        tabindex="0"
                        aria-label="Interactive Needletail mesh topology. Drag to pan, use a wheel or trackpad gesture to zoom, and select a node for status."
                        on:pointerdown=move |event| {
                            event.prevent_default();
                            set_drag_start.set(Some((
                                event.client_x() as f64,
                                event.client_y() as f64,
                                map_pan_x.get(),
                                map_pan_y.get(),
                            )));
                        }
                        on:pointermove=move |event| {
                            if let Some((start_x, start_y, origin_x, origin_y)) = drag_start.get() {
                                set_map_pan_x.set(origin_x + event.client_x() as f64 - start_x);
                                set_map_pan_y.set(origin_y + event.client_y() as f64 - start_y);
                            }
                        }
                        on:pointerup=move |_| set_drag_start.set(None)
                        on:pointercancel=move |_| set_drag_start.set(None)
                        on:pointerleave=move |_| set_drag_start.set(None)
                        on:wheel=move |event| {
                            event.prevent_default();
                            let factor = (-event.delta_y() * 0.0015).exp();
                            set_map_zoom.update(|value| *value = (*value * factor).clamp(1.0, 3.0));
                        }
                        on:dblclick=move |event| {
                            event.prevent_default();
                            set_map_zoom.update(|value| *value = (*value + 0.5).min(3.0));
                        }
                    >
                        <div class="map-zoom-controls" aria-label="Topology zoom">
                            <span>"VIEW"</span>
                            <button class:active=move || (map_zoom.get() - 1.0).abs() < 0.01 on:click=move |event| { event.stop_propagation(); set_map_zoom.set(1.0); }>"100%"</button>
                            <button class:active=move || (map_zoom.get() - 1.5).abs() < 0.01 on:click=move |event| { event.stop_propagation(); set_map_zoom.set(1.5); }>"150%"</button>
                            <button class:active=move || (map_zoom.get() - 2.0).abs() < 0.01 on:click=move |event| { event.stop_propagation(); set_map_zoom.set(2.0); }>"200%"</button>
                            <button class="map-reset" on:click=move |event| { event.stop_propagation(); set_map_zoom.set(1.0); set_map_pan_x.set(0.0); set_map_pan_y.set(0.0); }>"RESET"</button>
                            <small>{move || format!("{:.0}% · DRAG TO PAN · WHEEL TO ZOOM", map_zoom.get() * 100.0)}</small>
                        </div>
                        <div
                            class="world-map-stage"
                            style=move || format!("transform: translate3d({:.1}px, {:.1}px, 0) scale({:.3});", map_pan_x.get(), map_pan_y.get(), map_zoom.get())
                        >
                        <img src="/world-map.png" alt="" aria-hidden="true" />
                        <div class="map-graticule" aria-hidden="true"></div>
                        <svg class="network-links" viewBox="0 0 1000 500" preserveAspectRatio="none" aria-hidden="true">
                            <For
                                each=filtered_links
                                key=|link| link.key.clone()
                                children=move |link| {
                                    let title = format_network_link_title(&link);
                                    view! {
                                        <path
                                            class=format!("network-link {} {}", link.tone, link_role_class(&link.role))
                                            d=link.path.clone()
                                        >
                                            <title>{title}</title>
                                        </path>
                                    }
                                }
                            />
                        </svg>
                        <For
                            each=move || edge.get().map(|status| map_clusters(&status)).unwrap_or_default()
                            key=|cluster| cluster.key.clone()
                            children=move |cluster| {
                                let representative = cluster.nodes[0].clone();
                                let selected_id = representative.node_id.clone();
                                let selected_id_check = selected_id.clone();
                                let node_names = cluster.nodes.iter().map(|node| node.node_id.as_str()).collect::<Vec<_>>().join(", ");
                                let region = nonempty_owned(representative.region.clone(), "region pending");
                                let location = node_location_label(&representative);
                                let label = if cluster.nodes.len() == 1 {
                                    location.clone()
                                } else {
                                    format!("{} · {}", location, cluster.nodes.len())
                                };
                                let tone = edge.get().map(|status| cluster_health_tone(&status, &cluster)).unwrap_or("warn");
                                let is_collector = edge.get().is_some_and(|status| {
                                    verified_collector_node_id(
                                        &status.orchestration.collector,
                                        status.updated_unix_ms,
                                    )
                                    .is_some_and(|leader| {
                                        cluster.nodes.iter().any(|node| node.node_id == leader)
                                    })
                                });
                                view! {
                                    <button
                                        class=move || {
                                            let is_sel = selected_node.get().as_deref() == Some(selected_id_check.as_str());
                                            format!(
                                                "map-node {tone} {} {}",
                                                if is_collector { "collector" } else { "" },
                                                if is_sel { "selected" } else { "" }
                                            )
                                        }
                                        style=format!("left:{:.3}%;top:{:.3}%", cluster.left, cluster.top)
                                        title=format!("{} · {} · {}", location, region, node_names)
                                        on:click=move |_| set_selected_node.set(Some(selected_id.clone()))
                                    >
                                        <i></i><span>{if is_collector { format!("{label} ★") } else { label }}</span>
                                    </button>
                                }
                            }
                        />
                        <div class="map-empty" class:hidden=move || edge.get().is_some_and(|status| !map_clusters(&status).is_empty())>
                            "Waiting for node coordinates"
                        </div>
                        <div class="map-topology-notice" class:hidden=move || !edge.get().is_some_and(|status| network_links(&status).is_empty())>
                            "Topology links unavailable"
                        </div>
                        </div>
                    </div>
                    <MapNodeDetail edge selected=selected_node />
                </div>
                <NetworkLinkTable edge lane_filter />
            </div>
        }
    }

    #[component]
    fn NetworkLinkTable(
        edge: ReadSignal<Option<MeshStatus>>,
        lane_filter: ReadSignal<&'static str>,
    ) -> impl IntoView {
        let links = move || {
            let filter = lane_filter.get();
            edge.get()
                .map(|status| {
                    network_links(&status)
                        .into_iter()
                        .filter(|link| match filter {
                            "primary" => link_role_class(&link.role) == "primary",
                            "repair" => link_role_class(&link.role) == "warm",
                            _ => true,
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        view! {
            <section class="data-panel table-panel" aria-label="Topology link details">
                <header class="panel-title">
                    <h3>"Topology links"</h3>
                    <span>{move || format!("{} shown", links().len())}</span>
                </header>
                <div class="table-shell">
                    <table>
                        <thead>
                            <tr><th>"From"</th><th>"To"</th><th>"Lane"</th><th>"State"</th><th>"RTT"</th><th>"Jitter"</th><th>"Loss"</th><th>"Throughput"</th><th>"Samples"</th><th>"Observed"</th><th>"Generation"</th></tr>
                        </thead>
                        <tbody>
                            <For
                                each=links
                                key=|link| link.key.clone()
                                let(link)
                            >
                                <tr>
                                    <td class="strong-cell link-node"><span>{node_location_label(&link.from)}</span><small>{link.from.node_id.clone()}</small></td>
                                    <td class="strong-cell link-node"><span>{node_location_label(&link.to)}</span><small>{link.to.node_id.clone()}</small></td>
                                    <td><span class=format!("lane-tag {}", link_role_class(&link.role))>{link.role.clone()}</span></td>
                                    <td><StatePill state=nonempty_owned(link.state, "unreported") /></td>
                                    <td class="mono-cell">{link.rtt_ms.map(|value| format!("{value:.1} ms")).or_else(|| link.rtt_us.map(format_duration_us)).unwrap_or_else(|| "unreported".to_owned())}</td>
                                    <td class="mono-cell">{link.jitter_ms.map(|value| format!("{value:.1} ms")).unwrap_or_else(|| "unreported".to_owned())}</td>
                                    <td class="mono-cell">{link.loss_percent.map(|value| format!("{value:.2}%")).unwrap_or_else(|| "unreported".to_owned())}</td>
                                    <td class="mono-cell">{link.throughput_bps.map(format_bps).unwrap_or_else(|| "unreported".to_owned())}</td>
                                    <td class="mono-cell">{link.sample_count}</td>
                                    <td class="mono-cell">{if link.observed_unix_ms > 0 { snapshot_age_ms(link.observed_unix_ms).map(format_age_ms).unwrap_or_else(|| "now".to_owned()) } else { link.reporting.clone() }}</td>
                                    <td class="mono-cell">{optional_u64(link.generation)}</td>
                                </tr>
                            </For>
                        </tbody>
                    </table>
                </div>
            </section>
        }
    }

    #[component]
    fn MapNodeDetail(
        edge: ReadSignal<Option<MeshStatus>>,
        selected: ReadSignal<Option<String>>,
    ) -> impl IntoView {
        view! {
            <aside class="map-detail">
                {move || {
                    let status = edge.get();
                    let selected_id = selected.get();
                    let node = status.as_ref().and_then(|status| {
                        selected_id
                            .as_ref()
                            .and_then(|id| status.nodes.iter().find(|node| &node.node_id == id))
                            .or_else(|| {
                                verified_collector_node_id(&status.orchestration.collector, status.updated_unix_ms)
                                    .and_then(|leader| status.nodes.iter().find(|node| node.node_id == leader))
                            })
                            .or_else(|| status.nodes.iter().find(|node| node.node_id == status.node.node_id))
                            .or_else(|| status.nodes.first())
                    });
                    match (status.as_ref(), node) {
                        (Some(status), Some(node)) => {
                            let tone = node_health_tone(status, node);
                            let collector = &status.orchestration.collector;
                            let collector_current =
                                collector_is_current(collector, status.updated_unix_ms);
                            let cluster_size = status
                                .nodes
                                .iter()
                                .filter(|candidate| same_node_location(candidate, node))
                                .count();
                            let reported_leader = collector
                                .leader_node_id
                                .as_ref()
                                .is_some_and(|leader| leader == &node.node_id);
                            let collector_role = if collector_current && reported_leader {
                                "Active collector"
                            } else if reported_leader {
                                "Reported leader · unverified"
                            } else if collector_current {
                                "Follower"
                            } else if collector.reported() {
                                "Election state unverified"
                            } else {
                                "Unreported"
                            };
                            let adjacent_links = network_links(status)
                                .into_iter()
                                .filter(|link| link.from.node_id == node.node_id || link.to.node_id == node.node_id)
                                .take(5)
                                .collect::<Vec<_>>();
                            let node_id_ref = node.node_id.clone();
                            view! {
                                <div class="map-detail-content">
                                    <div class="map-detail-title">
                                        <span class=format!("state-mark {tone}")></span>
                                        <div>
                                            <strong>{node_location_label(node)}</strong>
                                            <span>{format!("{} · {}", node.node_id, collector_role)}</span>
                                        </div>
                                    </div>
                                    <dl>
                                        <div><dt>"Status"</dt><dd>{node_health_label(status, node)}</dd></div>
                                        <div><dt>"Role"</dt><dd>{nonempty_owned(node.role.clone(), "unreported")}</dd></div>
                                        <div><dt>"Cloud region"</dt><dd>{format!("{} / {}", node_provider_label(node), nonempty_owned(node.region.clone(), "unreported"))}</dd></div>
                                        <div><dt>"Nodes at location"</dt><dd>{cluster_size}</dd></div>
                                        <div><dt>"Coordinates"</dt><dd>{format_node_coordinates(node)}</dd></div>
                                        <div><dt>"Snapshot"</dt><dd>{node_snapshot_label(status, node)}</dd></div>
                                        <div><dt>"Active streams"</dt><dd>{format!("{} ({} origin)", node.active_streams, node.contributor_streams)}</dd></div>
                                        <div><dt>"Egress capacity"</dt><dd>{format_bps(node.egress_capacity_bps)}</dd></div>
                                        <div><dt>"Storage"</dt><dd>{node.storage_percent().map(|value| format!("{value:.1}%")).unwrap_or_else(|| "pending".to_owned())}</dd></div>
                                    </dl>
                                    {(!adjacent_links.is_empty()).then(|| view! {
                                        <div class="map-detail-links">
                                            <span class="map-detail-links-title">"Connected hops"</span>
                                            {adjacent_links.into_iter().map(|link| {
                                                let peer = if link.from.node_id == node_id_ref {
                                                    format!("→ {}", node_location_label(&link.to))
                                                } else {
                                                    format!("← {}", node_location_label(&link.from))
                                                };
                                                let rtt = link.rtt_ms
                                                    .map(|v| format!("{v:.1} ms"))
                                                    .or_else(|| link.rtt_us.map(format_duration_us))
                                                    .unwrap_or_else(|| "—".to_owned());
                                                let cls = format!("map-detail-link-chip {}", link_role_class(&link.role));
                                                view! {
                                                    <div class=cls>
                                                        <span>{peer}</span>
                                                        <b>{rtt}</b>
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    })}
                                    <a class="map-detail-cta" href="#nodes">"Open node details →"</a>
                                </div>
                            }.into_any()
                        }
                        _ => view! {
                            <div class="map-detail-empty"><strong>"No node selected"</strong><span>"Select any node on the map to inspect its live telemetry."</span></div>
                        }.into_any(),
                    }
                }}
            </aside>
        }
    }

    #[component]
    fn SectionHeading(
        kicker: &'static str,
        title: &'static str,
        detail: &'static str,
    ) -> impl IntoView {
        view! {
            <header class="section-heading">
                <div><p>{kicker}</p><h2>{title}</h2></div>
                <span>{detail}</span>
            </header>
        }
    }

    #[component]
    fn ServiceHealth(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        let state = move || {
            let contrib = contrib.get();
            let edge = edge.get();
            if contrib.is_none() || edge.is_none() {
                "Telemetry unavailable".to_owned()
            } else {
                let alerts = actionable_alert_count(contrib.as_ref(), edge.as_ref());
                format!(
                    "{alerts} actionable alert{}",
                    if alerts == 1 { "" } else { "s" }
                )
            }
        };
        let tone = move || {
            let contrib = contrib.get();
            let edge = edge.get();
            if contrib.is_none() || edge.is_none() {
                "warn"
            } else if actionable_alert_count(contrib.as_ref(), edge.as_ref()) == 0 {
                "healthy"
            } else {
                "error"
            }
        };
        view! {
            <article class=move || format!("hero-card service {}", tone())>
                <p class="card-label">"Service alerts"</p>
                <div class="hero-value"><i></i><strong>{state}</strong></div>
                <div class="detail-list">
                    <div class="detail-row">
                        <span>"Contributor state"</span>
                        <b>{move || contrib.get().map(|s| nonempty_owned(s.health.state, "waiting")).unwrap_or_else(|| "connecting".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Relay ingress errors"</span>
                        <b>{move || edge.get().map(|s| s.relay_session.errors().to_string()).unwrap_or_else(|| "—".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Remote node snapshots"</span>
                        <b>{move || format_global_snapshot_freshness(edge.get().as_ref())}</b>
                    </div>
                </div>
            </article>
        }
    }

    #[component]
    fn RouteAssignmentSummary(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <article class="hero-card delivery">
                <p class="card-label">"Relay topology"</p>
                <div class="hero-value">
                    <strong>{move || {
                        let delivery = effective_delivery(edge.get().as_ref());
                        delivery.fabric_label().unwrap_or("Topology not reported")
                    }}</strong>
                </div>
                <div class="detail-list">
                    <div class="detail-row">
                        <span>"Delivery class"</span>
                        <b>{move || effective_delivery(edge.get().as_ref()).delivery_class.unwrap_or_else(|| "pending".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Generation"</span>
                        <b>{move || optional_u64(effective_delivery(edge.get().as_ref()).generation)}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Route state"</span>
                        <b>{move || {
                            let delivery = effective_delivery(edge.get().as_ref());
                            delivery
                                .route_state
                                .clone()
                                .unwrap_or_else(|| delivery.readiness_label().to_owned())
                        }}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Path stretch"</span>
                        <b>{move || effective_delivery(edge.get().as_ref()).path_stretch.map(|value| format!("{value:.2}×")).unwrap_or_else(|| "pending".to_owned())}</b>
                    </div>
                </div>
            </article>
        }
    }

    #[component]
    fn DeadlineHealth(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        let tone = move || {
            let contributor_misses = contrib
                .get()
                .and_then(|status| status.runtime.relay_session.deadline_misses)
                .unwrap_or(0);
            let edge_drops = edge
                .get()
                .map(|status| status.relay_session.deadline_drops)
                .unwrap_or(0);
            if contributor_misses > 0 || edge_drops > 0 {
                "error"
            } else if contrib
                .get()
                .and_then(|status| status.runtime.relay_session.last_deadline_headroom_us)
                .is_some()
            {
                "healthy"
            } else {
                "warn"
            }
        };
        let headroom_pct = move || {
            contrib
                .get()
                .and_then(|s| {
                    let budget_us = s.mesh.relay_deadline_ms.saturating_mul(1_000);
                    let headroom = s.runtime.relay_session.last_deadline_headroom_us?;
                    (budget_us > 0).then(|| ((headroom as f64 / budget_us as f64) * 100.0).clamp(4.0, 100.0))
                })
                .unwrap_or(0.0)
        };
        view! {
            <article class=move || format!("hero-card deadline {}", tone())>
                <p class="card-label">"Deadline health"</p>
                <div class="hero-value">
                    <strong>{move || contrib.get().and_then(|s| s.runtime.relay_session.last_deadline_headroom_us)
                        .map(|value| format!("{} headroom", format_duration_us(value)))
                        .unwrap_or_else(|| "Awaiting first object".to_owned())}</strong>
                </div>
                <div class="hero-meter">
                    <i style=move || format!("width:{:.1}%", headroom_pct())></i>
                </div>
                <div class="detail-list">
                    <div class="detail-row">
                        <span>"Object budget"</span>
                        <b>{move || contrib.get().map(|s| if s.mesh.relay_deadline_ms == 0 { "pending".to_owned() } else { format!("{} ms", s.mesh.relay_deadline_ms) }).unwrap_or_else(|| "pending".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Receiver deadline drops"</span>
                        <b>{move || edge.get().map(|s| s.relay_session.deadline_drops.to_string()).unwrap_or_else(|| "—".to_owned())}</b>
                    </div>
                    <div class="detail-row">
                        <span>"Emission hits / misses"</span>
                        <b>{move || contrib.get().map(|s| {
                            let relay = s.runtime.relay_session;
                            match (relay.deadline_hits, relay.deadline_misses) {
                                (Some(hits), Some(misses)) => format!("{hits} / {misses}"),
                                _ => "telemetry pending".to_owned(),
                            }
                        }).unwrap_or_else(|| "pending".to_owned())}</b>
                    </div>
                </div>
            </article>
        }
    }

    #[component]
    fn IngestLane(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <article class="lane-card ingress">
                <div class="lane-head">
                    <div class="lane-index">"01 · INGEST"</div>
                    {move || {
                        let s = contrib.get().map(|s| nonempty_owned(s.health.state, "waiting")).unwrap_or_else(|| "connecting".to_owned());
                        view! { <StatePill state=s /> }
                    }}
                </div>
                <p>"Contributor ingest"</p>
                <strong>{move || contrib.get().map(|s| codec_summary(&s.runtime.fmp4.video_codec, s.runtime.fmp4.video_width, s.runtime.fmp4.video_height, &s.runtime.fmp4.audio_codec)).unwrap_or_else(|| "connecting".to_owned())}</strong>
                <span>{move || contrib.get().map(|s| format!("{} canonical fMP4 objects", s.runtime.fmp4.parts)).unwrap_or_else(|| "No contributor telemetry".to_owned())}</span>
                <small>{move || contrib.get().and_then(|s| s.health.last_input_age_ms).map(|age| format!("last input {}", format_age(age))).unwrap_or_else(|| "waiting for contributor media".to_owned())}</small>
            </article>
        }
    }

    #[component]
    fn SourceLane(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <article class=move || format!("lane-card source {}", contrib.get().map(|s| if s.mesh.relay_primary_configured { "healthy" } else { "warn" }).unwrap_or("warn"))>
                <div class="lane-head">
                    <div class="lane-index">"02A · PRIMARY"</div>
                    {move || {
                        let s = contrib.get().map(|s| nonempty_owned(s.runtime.relay_session.primary_lane_state, "active")).unwrap_or_else(|| "pending".to_owned());
                        view! { <StatePill state=s /> }
                    }}
                </div>
                <p>"Primary source lane"</p>
                <strong>{move || contrib.get().and_then(|s| s.mesh.relay_primary_target).unwrap_or_else(|| "Awaiting route".to_owned())}</strong>
                <span>{move || contrib.get().map(|s| {
                    let carrier = s.mesh.relay_carrier.unwrap_or_else(|| "carrier pending".to_owned());
                    let trust = trust_label(s.mesh.relay_trust.as_deref());
                    let rtt = if s.mesh.relay_path_rtt_ms > 0.0 {
                        format!(" · {:.1} ms RTT", s.mesh.relay_path_rtt_ms)
                    } else {
                        String::new()
                    };
                    format!("{carrier} · {trust}{rtt}")
                }).unwrap_or_else(|| "carrier telemetry pending".to_owned())}</span>
                <small>{move || contrib.get().map(|s| format!("{} source symbols · {:.3}% loss", s.runtime.relay_session.source_datagrams, s.mesh.relay_path_loss_fraction * 100.0)).unwrap_or_default()}</small>
            </article>
        }
    }

    #[component]
    fn RepairLane(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <article class=move || format!("lane-card repair {}", contrib.get().map(|s| if s.mesh.relay_secondary_configured { "healthy" } else { "warn" }).unwrap_or("warn"))>
                <div class="lane-head">
                    <div class="lane-index">"02B · WARM REPAIR"</div>
                    {move || {
                        let s = contrib.get().map(|s| nonempty_owned(s.runtime.relay_session.secondary_lane_state, "warm repair")).unwrap_or_else(|| "pending".to_owned());
                        view! { <StatePill state=s /> }
                    }}
                </div>
                <p>"Warm-secondary repair lane"</p>
                <strong>{move || contrib.get().and_then(|s| s.mesh.relay_secondary_target).unwrap_or_else(|| "Warm path unavailable".to_owned())}</strong>
                <span>{move || contrib.get().map(|s| {
                    if s.mesh.relay_secondary_configured {
                        let rtt = if s.mesh.relay_secondary_path_rtt_ms > 0.0 {
                            format!("{:.1} ms RTT · {:.1} ms jitter", s.mesh.relay_secondary_path_rtt_ms, s.mesh.relay_secondary_path_jitter_ms)
                        } else {
                            "warm repair lane armed".to_owned()
                        };
                        format!("independent parent · {rtt}")
                    } else {
                        "repair path not reported".to_owned()
                    }
                }).unwrap_or_else(|| "route telemetry pending".to_owned())}</span>
                <small>{move || contrib.get().map(|s| format!("{} repair symbols · {} fallback objects", s.runtime.relay_session.repair_datagrams, s.runtime.relay_session.repair_primary_fallback_objects)).unwrap_or_default()}</small>
            </article>
        }
    }

    #[component]
    fn EdgeLane(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <article class=move || format!("lane-card edge {}", edge.get().map(|s| if s.relay_session.errors() == 0 { "healthy" } else { "error" }).unwrap_or("warn"))>
                <div class="lane-head">
                    <div class="lane-index">"03 · PLAYOUT"</div>
                    {move || {
                        let s = edge.get().map(|s| if s.relay_session.errors() == 0 { "healthy".to_owned() } else { "attention".to_owned() }).unwrap_or_else(|| "connecting".to_owned());
                        view! { <StatePill state=s /> }
                    }}
                </div>
                <p>"Playback-edge recovery"</p>
                <strong>{move || edge.get().map(|s| format!("{} · {}", nonempty_owned(s.node.node_id, "edge"), nonempty_owned(s.node.region, "region pending"))).unwrap_or_else(|| "connecting".to_owned())}</strong>
                <span>{move || edge.get().map(|s| format!("{} primary · {} secondary sessions", s.relay_session.primary_sessions, s.relay_session.secondary_sessions)).unwrap_or_default()}</span>
                <small>{move || edge.get().map(|s| format!("{} decoded · {} FEC-recovered · {} symbols reconstructed", s.relay_session.decoded_objects, s.relay_session.fec_recovered_objects, s.relay_session.fec_recovered_source_symbols)).unwrap_or_default()}</small>
            </article>
        }
    }

    #[component]
    fn PublicationPanel(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <section class="data-panel publication-panel">
                <SectionHeading kicker="PUBLICATION" title="Contiguous object progress" detail="Contributor and edge commit watermarks." />
                <div class="watermark-grid">
                    <Watermark title="Contributor" publication=move || contrib.get().map(|status| status.publication).unwrap_or_default() />
                    <Watermark title="Playback edge" publication=move || edge.get().map(|status| status.publication).unwrap_or_default() />
                </div>
            </section>
        }
    }

    #[component]
    fn Watermark<P>(title: &'static str, publication: P) -> impl IntoView
    where
        P: Fn() -> PublicationSnapshot + Clone + Send + Sync + 'static,
    {
        let publication = StoredValue::new(publication);
        view! {
            <article class="watermark">
                <p>{title}</p>
                <div><span>"Source epoch"</span><strong>{move || format_publication_value(publication.get_value()().canonical_epoch)}</strong></div>
                <div><span>"Epoch activation"</span><strong>{move || format_publication_duration(publication.get_value()().canonical_epoch_activation_delay_us)}</strong></div>
                <div><span>"Contiguous"</span><strong>{move || format_publication_value(publication.get_value()().contiguous_object)}</strong></div>
                <div><span>"Head"</span><strong>{move || format_publication_value(publication.get_value()().head_object)}</strong></div>
                <div><span>"Known gaps"</span><strong>{move || format_publication_value(publication.get_value()().gap_count)}</strong></div>
            </article>
        }
    }

    #[component]
    fn StreamSummary(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <section class="data-panel compact-summary">
                <SectionHeading kicker="LIVE STATE" title="Publication health" detail="Bounded service-side stream inventory." />
                <div class="summary-metrics four">
                    <SmallMetric label="Contributor streams" value=move || contrib.get().map(|s| s.runtime.streams.len().to_string()).unwrap_or_else(|| "—".to_owned()) />
                    <SmallMetric label="Active delivery streams" value=move || edge.get().map(|s| s.aggregate.active_streams.to_string()).unwrap_or_else(|| "—".to_owned()) />
                    <SmallMetric label="Latest fMP4" value=move || contrib.get().and_then(|status| status.publication.head_object).map(|v| v.to_string()).unwrap_or_else(|| "not reported".to_owned()) />
                    <SmallMetric label="Known edge gaps" value=move || edge.get().and_then(|status| status.publication.gap_count).map(|v| v.to_string()).unwrap_or_else(|| "not reported".to_owned()) />
                </div>
            </section>
        }
    }

    #[component]
    fn ContributorStreams(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Contributor publications" detail="Input → fMP4 → RelaySession" />
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Stream"</th><th>"State"</th><th>"Input"</th><th>"fMP4"</th><th>"Codecs"</th><th>"Last output"</th><th>"Errors"</th></tr></thead>
                        <tbody>
                            <For
                                each=move || contrib.get().map(|status| bounded_contrib_streams(&status)).unwrap_or_default()
                                key=|stream| stream.stream_id_text.clone()
                                let(stream)
                            >
                                <tr>
                                    <td class="strong-cell">{nonempty_owned(stream.stream_id_text.clone(), "unnamed")}</td>
                                    <td><StatePill state=stream.state.clone() /></td>
                                    <td>{format!("{} · {}", stream.input_units, format_bytes(stream.input_bytes))}</td>
                                    <td>{format!("{} parts · head {}", stream.fmp4_parts, optional_u64(stream.latest_fmp4_sequence))}</td>
                                    <td>{codec_summary(&stream.video_codec, stream.video_width, stream.video_height, &stream.audio_codec)}</td>
                                    <td>{stream.last_fmp4_age_ms.map(format_age).unwrap_or_else(|| "pending".to_owned())}</td>
                                    <td>{stream.mesh_errors.saturating_add(stream.fmp4_publish_errors)}</td>
                                </tr>
                            </For>
                        </tbody>
                    </table>
                </div>
                {move || contrib.get().is_some_and(|status| status.runtime.streams.is_empty()).then(|| view! { <p class="awaiting">"Waiting for the first contributor stream."</p> })}
            </section>
        }
    }

    #[component]
    fn EdgeStreams(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Playback-edge publications" detail="Canonical object identity, contiguous availability, gaps, and staleness" />
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Stream"</th><th>"Node"</th><th>"Listen"</th><th>"Source epoch"</th><th>"Epoch activation"</th><th>"Canonical head"</th><th>"Contiguous"</th><th>"Lag"</th><th>"Known gaps"</th><th>"Last ingest"</th><th>"State"</th></tr></thead>
                        <tbody>
                            <For
                                each=move || edge.get().map(|status| bounded_edge_streams(&status)).unwrap_or_default()
                                key=|stream| format!("{}:{}", stream.node_id, stream.stream_id_text)
                                let(stream)
                            >
                                <tr>
                                    <td class="strong-cell">{nonempty_owned(stream.stream_id_text.clone(), "unnamed")}</td>
                                    <td class="strong-cell link-node">
                                        <span>{edge.get()
                                            .and_then(|status| status.nodes.iter().find(|n| n.node_id == stream.node_id).map(node_location_label))
                                            .unwrap_or_else(|| nonempty_owned(stream.node_id.clone(), "edge"))}</span>
                                        <small>{stream.node_id.clone()}</small>
                                    </td>
                                    <td><EdgePlayerLinks edge node_id=stream.node_id.clone() stream_id=stream.stream_id_text.clone() /></td>
                                    <td>{format_publication_value(stream.canonical_epoch)}</td>
                                    <td class="mono-cell">{format_publication_duration(stream.canonical_epoch_activation_delay_us)}</td>
                                    <td>{format_publication_value(stream.head_object)}</td>
                                    <td>{format_publication_value(stream.contiguous_object)}</td>
                                    <td>{stream.mesh_lag_parts.map(|lag| format!("{lag} parts")).unwrap_or_else(|| "pending".to_owned())}</td>
                                    <td>{format_publication_value(stream.gap_count)}</td>
                                    <td>{stream.last_ingest_age_ms.map(format_age).unwrap_or_else(|| "pending".to_owned())}</td>
                                    <td><StatePill state=edge_stream_state(stream.stale(), stream.mesh_lag_parts) /></td>
                                </tr>
                            </For>
                        </tbody>
                    </table>
                </div>
                {move || edge.get().is_some_and(|status| status.streams.is_empty()).then(|| view! { <p class="awaiting">"Waiting for playback-edge stream telemetry."</p> })}
            </section>
        }
    }

    #[component]
    fn EdgePlayerLinks(
        edge: ReadSignal<Option<MeshStatus>>,
        node_id: String,
        stream_id: String,
    ) -> impl IntoView {
        let flac_node = node_id.clone();
        let flac_stream = stream_id.clone();
        let opus_node = node_id;
        let opus_stream = stream_id;
        view! {
            <div class="player-links">
                <a
                    class="player-link lossless"
                    href=move || edge_player_url(edge.get(), &flac_node, &flac_stream, "flac")
                    target="_blank"
                    rel="noopener noreferrer"
                    title="Open the lossless player on this regional edge"
                >"FLAC"</a>
                <a
                    class="player-link"
                    href=move || edge_player_url(edge.get(), &opus_node, &opus_stream, "opus")
                    target="_blank"
                    rel="noopener noreferrer"
                    title="Open the Opus player on this regional edge"
                >"OPUS"</a>
            </div>
        }
    }

    fn edge_player_url(
        status: Option<MeshStatus>,
        node_id: &str,
        stream_id: &str,
        format: &str,
    ) -> String {
        status
            .and_then(|status| {
                status
                    .nodes
                    .into_iter()
                    .find(|node| node.node_id == node_id)
                    .and_then(|node| node.public_endpoint)
            })
            .map(|endpoint| {
                format!(
                    "{}/{stream_id}?format={format}",
                    endpoint.trim_end_matches('/')
                )
            })
            .unwrap_or_else(|| "#".to_owned())
    }

    #[component]
    fn ContributorSummary(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <div class="summary-grid">
                <SummaryCard label="Ingest sessions" value=move || contrib.get().map(|s| s.runtime.ingest_sessions.active.to_string()).unwrap_or_else(|| "—".to_owned()) detail=move || contrib.get().map(|s| format!("{} started · {} ended", s.runtime.ingest_sessions.started, s.runtime.ingest_sessions.ended)).unwrap_or_else(|| "telemetry opening".to_owned()) />
                <SummaryCard label="fMP4 output" value=move || contrib.get().map(|s| s.runtime.fmp4.parts.to_string()).unwrap_or_else(|| "—".to_owned()) detail=move || contrib.get().map(|s| format!("{} · {}", codec_summary(&s.runtime.fmp4.video_codec, s.runtime.fmp4.video_width, s.runtime.fmp4.video_height, &s.runtime.fmp4.audio_codec), format_bytes(s.runtime.fmp4.bytes))).unwrap_or_else(|| "codec telemetry pending".to_owned()) />
                <SummaryCard label="MPEG-TS input" value=move || contrib.get().map(|s| s.runtime.mpeg_ts.slots.to_string()).unwrap_or_else(|| "—".to_owned()) detail=move || contrib.get().map(|s| format!("{} continuity errors · {} drops", s.runtime.mpeg_ts.continuity_errors, s.runtime.mpeg_ts.payload_drops)).unwrap_or_else(|| "telemetry opening".to_owned()) />
                <SummaryCard label="Contributor LL-HLS" value=move || contrib.get().map(|s| s.runtime.hls.responses_total.to_string()).unwrap_or_else(|| "—".to_owned()) detail=move || contrib.get().map(|s| format!("{} errors · {} not found", s.runtime.hls.response_errors, s.runtime.hls.response_not_found)).unwrap_or_else(|| "telemetry opening".to_owned()) />
            </div>
        }
    }

    #[component]
    fn SummaryCard<V, D>(label: &'static str, value: V, detail: D) -> impl IntoView
    where
        V: Fn() -> String + Send + Sync + 'static,
        D: Fn() -> String + Send + Sync + 'static,
    {
        view! {
            <article class="summary-card">
                <span>{label}</span>
                <strong>{value}</strong>
                <small>{detail}</small>
            </article>
        }
    }

    #[component]
    fn SmallMetric<V>(label: &'static str, value: V) -> impl IntoView
    where
        V: Fn() -> String + Send + Sync + 'static,
    {
        view! { <article class="small-metric"><span>{label}</span><strong>{value}</strong></article> }
    }

    #[component]
    fn ListenerTable(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Ingest listeners" detail="Configuration joined with live protocol counters" />
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Protocol"</th><th>"Listener"</th><th>"Session state"</th><th>"Units / bytes"</th><th>"Output"</th><th>"Protocol detail"</th></tr></thead>
                        <tbody>
                            <For
                                each=move || contrib.get().map(|status| status.listeners.into_iter().take(8).collect::<Vec<_>>()).unwrap_or_default()
                                key=|listener| listener.protocol.clone()
                                let(listener)
                            >
                                <ListenerRow listener contrib />
                            </For>
                        </tbody>
                    </table>
                </div>
            </section>
        }
    }

    #[component]
    fn ListenerRow(
        listener: ListenerStatus,
        contrib: ReadSignal<Option<ContribStatus>>,
    ) -> impl IntoView {
        let protocol = listener.protocol.clone();
        let protocol_for_state = protocol.clone();
        let runtime_state = move || {
            contrib
                .get()
                .and_then(|status| protocol_runtime(&status, &protocol_for_state))
                .unwrap_or_default()
        };
        let runtime_totals = move || {
            contrib
                .get()
                .and_then(|status| protocol_runtime(&status, &protocol))
                .unwrap_or_default()
        };
        let configured_state = if listener.enabled {
            "listening"
        } else {
            "available"
        };
        view! {
            <tr>
                <td><span class="protocol-badge">{listener.protocol.to_ascii_uppercase()}</span></td>
                <td>
                    <StatePill state=configured_state.to_owned() />
                    <small class="cell-detail">{listener.bind.clone().unwrap_or_else(|| "listener disabled".to_owned())}</small>
                </td>
                <td>{move || {
                    let runtime = runtime_state();
                    format!("{} active · {} ended", runtime.active_sessions, runtime.ended_sessions)
                }}</td>
                <td>{move || {
                    let runtime = runtime_totals();
                    format!("{} · {}", runtime.units, format_bytes(runtime.bytes))
                }}</td>
                <td>{format!("stream {} · {}", nonempty_owned(listener.output_stream_id.clone(), "pending"), nonempty_owned(listener.output_hls_path.clone(), "path pending"))}</td>
                <td>{listener_detail(&listener)}</td>
            </tr>
        }
    }

    #[component]
    fn IngestSessionTable(contrib: ReadSignal<Option<ContribStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Recent ingest sessions" detail="Latest bounded session activity across enabled protocols" />
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Session"</th><th>"Protocol"</th><th>"State"</th><th>"Stream"</th><th>"Input"</th><th>"Last activity"</th><th>"Endpoint"</th></tr></thead>
                        <tbody>
                            <For
                                each=move || contrib.get().map(|status| bounded_ingest_sessions(&status)).unwrap_or_default()
                                key=|session| format!("{}:{}", session.protocol, session.session_id)
                                let(session)
                            >
                                <IngestSessionRow session />
                            </For>
                        </tbody>
                    </table>
                </div>
                {move || contrib.get().is_some_and(|status| status.runtime.ingest_sessions.recent.is_empty()).then(|| view! { <p class="awaiting">"Waiting for the first protocol session."</p> })}
            </section>
        }
    }

    #[component]
    fn IngestSessionRow(session: IngestSession) -> impl IntoView {
        view! {
            <tr>
                <td class="mono-cell">{session.session_id}</td>
                <td class="strong-cell">{session.protocol.to_ascii_uppercase()}</td>
                <td><StatePill state=session.state.clone() /></td>
                <td>{format!("{} → {}", nonempty_owned(session.stream_id_text, "pending"), session.output_stream_id_text.unwrap_or_else(|| "pending".to_owned()))}</td>
                <td>{format!("{} · {} AU · {}", format_bytes(session.bytes), session.access_units, session.body_slots)}</td>
                <td>{format_age(session.age_ms)}</td>
                <td>{session.peer.or(session.path).unwrap_or_else(|| "endpoint pending".to_owned())}</td>
            </tr>
        }
    }

    #[component]
    fn FleetSummary(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <div class="summary-grid">
                <SummaryCard label="Visible nodes" value=move || edge.get().map(|s| s.nodes.len().to_string()).unwrap_or_else(|| "—".to_owned()) detail=move || format_global_snapshot_freshness(edge.get().as_ref()) />
                <SummaryCard label="Active streams" value=move || edge.get().map(|s| s.aggregate.active_streams.to_string()).unwrap_or_else(|| "—".to_owned()) detail=move || edge.get().map(|s| format!("{} contributor-origin streams", s.aggregate.contributor_streams)).unwrap_or_else(|| "telemetry opening".to_owned()) />
                <SummaryCard label="Active readers" value=move || edge.get().map(|s| s.edge_services.iter().map(|service| service.active_readers).sum::<u64>().to_string()).unwrap_or_else(|| "—".to_owned()) detail=move || edge.get().map(|s| format!("{} edge responses", s.edge_services.iter().map(|service| service.responses_total).sum::<u64>())).unwrap_or_else(|| "telemetry opening".to_owned()) />
                <SummaryCard label="Control dispatch" value=move || edge.get().map(|s| if s.orchestration.control_dispatch_ready { "enabled" } else { "disabled" }.to_owned()).unwrap_or_else(|| "—".to_owned()) detail=move || format_global_snapshot_freshness(edge.get().as_ref()) />
            </div>
        }
    }

    #[component]
    fn NodeTable(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        let (query, set_query) = signal(String::new());
        let (status_filter, set_status_filter) = signal("all");

        let filtered_nodes = move || {
            let needle = query.get().trim().to_ascii_lowercase();
            let filter = status_filter.get();
            edge.get()
                .map(|status| {
                    let leader = verified_collector_node_id(
                        &status.orchestration.collector,
                        status.updated_unix_ms,
                    );
                    bounded_nodes(&status)
                        .into_iter()
                        .map(|node| {
                            let is_collector = leader.as_ref().is_some_and(|id| id == &node.node_id);
                            let state = node_health_label(&status, &node).to_owned();
                            let tone = node_health_tone(&status, &node);
                            (node, is_collector, state, tone)
                        })
                        .filter(|(node, is_collector, _, tone)| {
                            let matches_filter = match filter {
                                "healthy" => *tone == "healthy",
                                "attention" => *tone != "healthy",
                                "collector" => *is_collector,
                                _ => true,
                            };
                            let matches_query = needle.is_empty()
                                || node.node_id.to_ascii_lowercase().contains(&needle)
                                || node.region.to_ascii_lowercase().contains(&needle)
                                || node.provider.to_ascii_lowercase().contains(&needle)
                                || node_location_label(node).to_ascii_lowercase().contains(&needle);
                            matches_filter && matches_query
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };

        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Node fleet" detail="Capacity, storage utilization, active streams, and collector role" />
                <div class="table-toolbar">
                    <div class="filter-pills" role="group" aria-label="Filter nodes">
                        <button
                            class=move || if status_filter.get() == "all" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_status_filter.set("all")
                        >"All"</button>
                        <button
                            class=move || if status_filter.get() == "healthy" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_status_filter.set("healthy")
                        >"Healthy"</button>
                        <button
                            class=move || if status_filter.get() == "attention" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_status_filter.set("attention")
                        >"Attention"</button>
                        <button
                            class=move || if status_filter.get() == "collector" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_status_filter.set("collector")
                        >"Collector"</button>
                    </div>
                    <input
                        class="search-input"
                        type="search"
                        placeholder="Filter by node, region, or cloud…"
                        prop:value=move || query.get()
                        on:input=move |event| set_query.set(event_target_value(&event))
                    />
                </div>
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Node"</th><th>"Role"</th><th>"Provider / region"</th><th>"State"</th><th>"Active streams"</th><th>"Storage"</th><th>"Egress capacity"</th></tr></thead>
                        <tbody>
                            <For
                                each=filtered_nodes
                                key=|(node, _, _, _)| node.node_id.clone()
                                let(entry)
                            >
                                <NodeRow node=entry.0 is_collector=entry.1 state=entry.2 />
                            </For>
                        </tbody>
                    </table>
                </div>
                {move || edge.get().is_some_and(|status| status.nodes.is_empty()).then(|| view! { <p class="awaiting">"Waiting for the node inventory snapshot."</p> })}
            </section>
        }
    }

    #[component]
    fn NodeRow(node: EdgeNode, is_collector: bool, state: String) -> impl IntoView {
        let node_id = nonempty_owned(node.node_id.clone(), "node");
        let city = node_location_label(&node);
        let location = format!(
            "{} · {}",
            node_provider_label(&node),
            nonempty_owned(node.region.clone(), "region pending"),
        );
        let role = nonempty_owned(node.role.clone(), "role unreported");
        let storage_pct = node.storage_percent();
        let storage_label = storage_pct
            .map(|value| {
                format!(
                    "{value:.1}% · {} / {}",
                    format_bytes(node.used_storage_bytes),
                    format_bytes(node.total_storage_bytes)
                )
            })
            .unwrap_or_else(|| "capacity pending".to_owned());
        view! {
            <tr>
                <td class="strong-cell link-node"><span>{node_id}</span><small>{city}</small></td>
                <td>
                    {is_collector.then(|| view! { <span class="lane-tag primary" style="margin-right:6px">"collector"</span> })}
                    <span class="mono-cell">{role}</span>
                </td>
                <td>{location}</td>
                <td><StatePill state /></td>
                <td class="mono-cell">{format!("{} · {} origin", node.active_streams, node.contributor_streams)}</td>
                <td>
                    <div class="storage-cell">
                        <span class="mono-cell">{storage_label}</span>
                        {storage_pct.map(|pct| view! {
                            <div class="storage-bar"><i style=format!("width:{:.1}%", pct.clamp(2.0, 100.0))></i></div>
                        })}
                    </div>
                </td>
                <td class="mono-cell">{format_bps(node.egress_capacity_bps)}</td>
            </tr>
        }
    }

    #[component]
    fn EdgeServiceTable(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Playback-edge services" detail="Readers, responses, latency, errors, and recency" />
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Edge"</th><th>"State"</th><th>"Readers"</th><th>"Responses"</th><th>"Errors"</th><th>"p95"</th><th>"Last response"</th><th>"Playback"</th></tr></thead>
                        <tbody>
                            <For
                                each=move || edge.get().map(|status| bounded_edges(&status)).unwrap_or_default()
                                key=|service| format!("{}:{}", service.node_id, service.region)
                                let(service)
                            >
                                <EdgeServiceRow service />
                            </For>
                        </tbody>
                    </table>
                </div>
            </section>
        }
    }

    #[component]
    fn EdgeServiceRow(service: EdgeService) -> impl IntoView {
        let state = if service.draining {
            "draining"
        } else if service.response_errors > 0 {
            "attention"
        } else {
            "serving"
        };
        view! {
            <tr>
                <td class="strong-cell">{format!("{} · {}", nonempty_owned(service.node_id.clone(), "edge"), nonempty_owned(service.region.clone(), "region pending"))}</td>
                <td><StatePill state=state.to_owned() /></td>
                <td>{service.active_readers}</td>
                <td>{format!("{} · {}", service.responses_total.max(service.requests_served), format_bytes(service.bytes_served))}</td>
                <td>{format!("{} · {} 404", service.response_errors, service.response_not_found)}</td>
                <td class="mono-cell">{format_optional_duration(service.percentile_us(95))}</td>
                <td>{service.last_response_unix_ms.map(|seen| format_age(now_unix_ms().saturating_sub(seen))).unwrap_or_else(|| "pending".to_owned())}</td>
                <td>{service.playback_base_url.unwrap_or_else(|| "URL pending".to_owned())}</td>
            </tr>
        }
    }

    #[component]
    fn RouteAssignmentPanel(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <div class="route-assignment-grid">
                <article class="data-panel route-policy">
                    <PanelTitle title="Route assignment" detail="Controller assignment and measured constraints" />
                    <div class="route-assignment-value">
                        <strong>{move || effective_delivery(edge.get().as_ref()).fabric_label().unwrap_or("Awaiting assignment")}</strong>
                        <span
                            class=move || format!("state-pill {}", state_tone(effective_delivery(edge.get().as_ref()).readiness_label()))
                        >
                            {move || effective_delivery(edge.get().as_ref()).readiness_label()}
                        </span>
                    </div>
                    <div class="key-value-grid">
                        <span>"Delivery class"</span><b>{move || effective_delivery(edge.get().as_ref()).delivery_class.unwrap_or_else(|| "pending".to_owned())}</b>
                        <span>"Generation"</span><b>{move || optional_u64(effective_delivery(edge.get().as_ref()).generation)}</b>
                        <span>"Route state"</span><b>{move || effective_delivery(edge.get().as_ref()).route_state.unwrap_or_else(|| "pending".to_owned())}</b>
                        <span>"Path stretch"</span><b>{move || effective_delivery(edge.get().as_ref()).path_stretch.map(|value| format!("{value:.3}×")).unwrap_or_else(|| "pending".to_owned())}</b>
                        <span>"RaptorQ path input"</span><b>{move || contrib.get().map(|status| nonempty_owned(status.mesh.relay_path_observation_source, "pending")).unwrap_or_else(|| "pending".to_owned())}</b>
                        <span>"Path observation age"</span><b>{move || contrib.get().and_then(|status| status.mesh.relay_path_observed_at_unix_ms).map(|observed| format_age(now_unix_ms().saturating_sub(observed))).unwrap_or_else(|| "pending".to_owned())}</b>
                        <span>"Observed queue delay"</span><b>{move || contrib.get().filter(|status| status.mesh.relay_path_queue_delay_ms > 0.0).map(|status| format!("{:.2} ms", status.mesh.relay_path_queue_delay_ms)).unwrap_or_else(|| "pending".to_owned())}</b>
                    </div>
                </article>
                <RouteLaneCard role="Primary source" lane_class="primary-lane" lane=move || effective_delivery(edge.get().as_ref()).primary />
                <RouteLaneCard role="Warm secondary" lane_class="secondary-lane" lane=move || effective_delivery(edge.get().as_ref()).secondary />
            </div>
        }
    }

    #[component]
    fn RouteLaneCard<L>(role: &'static str, lane_class: &'static str, lane: L) -> impl IntoView
    where
        L: Fn() -> Option<RouteLane> + Clone + Send + Sync + 'static,
    {
        let lane = StoredValue::new(lane);
        view! {
            <article class=format!("data-panel route-lane-card {lane_class}")>
                <PanelTitle title=role detail="Assigned carrier path" />
                <strong class="route-node">{move || lane.get_value()().as_ref().and_then(|lane| lane.node_id.clone().or(lane.target.clone())).unwrap_or_else(|| "assignment pending".to_owned())}</strong>
                <div class="key-value-grid">
                    <span>"Carrier"</span><b>{move || lane.get_value()().and_then(|lane| lane.carrier).unwrap_or_else(|| "pending".to_owned())}</b>
                    <span>"Trust"</span><b>{move || lane.get_value()().and_then(|lane| lane.trust).unwrap_or_else(|| "pending".to_owned())}</b>
                    <span>"Lane state"</span><b>{move || lane.get_value()().and_then(|lane| lane.state).unwrap_or_else(|| "pending".to_owned())}</b>
                    <span>"Observation"</span><b>{move || lane.get_value()().and_then(|lane| lane.observation_source).unwrap_or_else(|| "pending".to_owned())}</b>
                    <span>"RTT / jitter"</span><b>{move || lane.get_value()().map(|lane| format!("{} / {}", format_optional_duration(lane.rtt_us), format_optional_duration(lane.jitter_us))).unwrap_or_else(|| "pending".to_owned())}</b>
                    <span>"Loss / deadline miss"</span><b>{move || lane.get_value()().map(|lane| format!("{} / {}", format_optional_ppm(lane.loss_ppm), format_optional_ppm(lane.deadline_miss_ppm))).unwrap_or_else(|| "pending".to_owned())}</b>
                </div>
            </article>
        }
    }

    #[component]
    fn RouteTable(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Active route inventory" detail="Bounded stream/cohort delivery assignments" />
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Stream / cohort"</th><th>"Fabric"</th><th>"Class"</th><th>"Generation"</th><th>"Primary"</th><th>"Warm secondary"</th><th>"Stretch"</th><th>"Readiness"</th></tr></thead>
                        <tbody>
                            <For
                                each=move || route_rows(edge.get().as_ref())
                                key=|route| format!("{}:{}:{}", route.stream_id_text.as_deref().unwrap_or("default"), route.destination.as_deref().unwrap_or("default"), route.generation.unwrap_or_default())
                                let(route)
                            >
                                <tr>
                                    <td class="strong-cell">{format!("{} · {}", route.stream_id_text.clone().unwrap_or_else(|| "current stream".to_owned()), route.destination.clone().unwrap_or_else(|| "current cohort".to_owned()))}</td>
                                    <td>{route.fabric_label().unwrap_or("pending")}</td>
                                    <td>{route.delivery_class.clone().unwrap_or_else(|| "pending".to_owned())}</td>
                                    <td>{optional_u64(route.generation)}</td>
                                    <td>{route_lane_compact(route.primary.as_ref())}</td>
                                    <td>{route_lane_compact(route.secondary.as_ref())}</td>
                                    <td>{route.path_stretch.map(|value| format!("{value:.3}×")).unwrap_or_else(|| "pending".to_owned())}</td>
                                    <td><StatePill state=route.readiness_label().to_owned() /></td>
                                </tr>
                            </For>
                        </tbody>
                    </table>
                </div>
            </section>
        }
    }

    #[component]
    fn RelayFabricTable(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel table-panel">
                <PanelTitle title="Relay RaptorQ counters" detail="Per-node source, secondary repair, forwarding, recovery, failover, and carrier latency" />
                <div class="table-shell">
                    <table>
                        <thead><tr><th>"Node"</th><th>"Assignment"</th><th>"State"</th><th>"Parents"</th><th>"Received source / repair"</th><th>"Children"</th><th>"Forwarded source / repair"</th><th>"Failover"</th><th>"FEC recovered"</th><th>"Warm replay"</th><th>"Publish → available p95"</th><th>"Processing p95 / p99"</th><th>"Forward p95 / max"</th><th>"Errors"</th></tr></thead>
                        <tbody>
                            <For
                                each=move || edge.get().map(|status| bounded_relay_nodes(&status)).unwrap_or_default()
                                key=|node| node.node_id.clone()
                                let(node)
                            >
                                <RelayFabricRow node />
                            </For>
                        </tbody>
                    </table>
                </div>
                {move || edge.get().and_then(|status| {
                    let shown = bounded_relay_nodes(&status).len();
                    (status.relay_nodes.len() > shown).then(|| view! {
                        <p class="table-limit-note">{format!("Showing {shown} of {} relay nodes.", status.relay_nodes.len())}</p>
                    })
                })}
                {move || edge.get().is_some_and(|status| status.relay_nodes.is_empty()).then(|| view! { <p class="awaiting">"Waiting for relay-node telemetry."</p> })}
            </section>
        }
    }

    #[component]
    fn RelayFabricRow(node: RelayNodeSession) -> impl IntoView {
        let relay = &node.relay_session;
        let assignment = if relay.primary_sessions > 0 && relay.secondary_sessions > 0 {
            "playback edge"
        } else if relay.downstream_children > 0 && relay.secondary_sessions > 0 {
            "warm repair relay"
        } else if relay.downstream_children > 0 {
            "primary source relay"
        } else {
            "relay endpoint"
        };
        let state = if relay.errors() > 0
            || relay.forward_errors > 0
            || relay.failover_controller_state == "secondary_unavailable"
        {
            "attention"
        } else if relay.controlled_sessions > 0 || relay.authenticated_sessions > 0 {
            "sessions established"
        } else {
            "waiting"
        };
        let parents = format!(
            "{} primary · {} secondary",
            relay.primary_sessions, relay.secondary_sessions
        );
        let received = format!("{} / {}", relay.source_datagrams, relay.repair_datagrams);
        let forwarded = format!(
            "{} / {}",
            relay.forwarded_source_datagrams, relay.forwarded_repair_datagrams
        );
        let failover = if relay.failover_controller_enabled > 0 {
            format!(
                "{} · {}↑ {}↓",
                nonempty_owned(relay.failover_controller_state.clone(), "arming"),
                relay.failover_promotions,
                relay.failover_demotions
            )
        } else if relay.failover_listeners > 0 {
            format!(
                "{} promoted / {} warm",
                relay.failover_promoted_children, relay.failover_listeners
            )
        } else {
            "—".to_owned()
        };
        let forward_latency = format!(
            "{} / {}",
            format_optional_duration(relay.forward_percentile_us(95)),
            if relay.forward_duration_count > 0 {
                format_duration_us(relay.forward_duration_max_us)
            } else {
                "—".to_owned()
            }
        );
        let processing_latency = format!(
            "{} / {}",
            format_optional_duration(relay.processing_percentile_us(95)),
            format_optional_duration(relay.processing_percentile_us(99))
        );
        let availability_latency = relay
            .publication_to_available_percentile_us(95)
            .map(|duration_us| {
                format!(
                    "{} · clock ±{}",
                    format_duration_us(duration_us),
                    format_duration_us(relay.publication_clock_error_max_us)
                )
            })
            .unwrap_or_else(|| "pending".to_owned());
        let errors = relay
            .datagrams_rejected
            .saturating_add(relay.forward_errors);
        let downstream_children = relay.downstream_children;
        let fec_recovered = format!(
            "{} objects / {} symbols",
            relay.fec_recovered_objects, relay.fec_recovered_source_symbols
        );
        let warm_replay = format!(
            "{} buffered / {} replayed",
            relay.warm_source_buffered_datagrams, relay.warm_source_replayed_datagrams
        );
        let node_label = format!(
            "{} · {}",
            nonempty_owned(node.node_id, "relay"),
            nonempty_owned(node.region, "region pending")
        );
        view! {
            <tr>
                <td class="strong-cell">{node_label}</td>
                <td>{assignment}</td>
                <td><StatePill state=state.to_owned() /></td>
                <td>{parents}</td>
                <td class="mono-cell">{received}</td>
                <td>{downstream_children}</td>
                <td class="mono-cell">{forwarded}</td>
                <td class="mono-cell">{failover}</td>
                <td>{fec_recovered}</td>
                <td>{warm_replay}</td>
                <td class="mono-cell">{availability_latency}</td>
                <td class="mono-cell">{processing_latency}</td>
                <td class="mono-cell">{forward_latency}</td>
                <td>{errors}</td>
            </tr>
        }
    }

    #[component]
    fn RaptorSummary(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <div class="raptor-groups">
                <section class="data-panel">
                    <PanelTitle title="RaptorQ erasure coding & emission" detail="Canonical symbol protection, lane outcomes, and stage p95" />
                    <div class="raptor-grid-compact">
                        <Metric label="Objects emitted" value=move || contrib.get().map(|s| s.runtime.relay_session.objects_sent.to_string()).unwrap_or_else(|| "—".to_owned()) detail="canonical objects" />
                        <Metric label="Source symbols" value=move || contrib.get().map(|s| s.runtime.relay_session.source_datagrams.to_string()).unwrap_or_else(|| "—".to_owned()) detail="primary lane" />
                        <Metric label="Repair symbols" value=move || contrib.get().map(|s| s.runtime.relay_session.repair_datagrams.to_string()).unwrap_or_else(|| "—".to_owned()) detail="warm-secondary lane" />
                        <Metric label="Repair overhead" value=move || contrib.get().and_then(|s| s.runtime.relay_session.repair_overhead_percent()).map(|value| format!("{value:.1}%")).unwrap_or_else(|| "—".to_owned()) detail="repair / all symbols" />
                        <Metric label="RaptorQ encode p95" value=move || contrib.get().and_then(|s| s.runtime.relay_session.stages.encode.percentile_us(95)).map(format_duration_us).unwrap_or_else(|| "pending".to_owned()) detail="SIMD object protection" />
                        <Metric label="Contributor total p95" value=move || contrib.get().and_then(|s| s.runtime.relay_session.stages.total.percentile_us(95)).map(format_duration_us).unwrap_or_else(|| "pending".to_owned()) detail="object → emitted symbols" />
                        <Metric label="Scheduler p95" value=move || contrib.get().and_then(|s| s.runtime.relay_session.stages.schedule.percentile_us(95)).map(format_duration_us).unwrap_or_else(|| "pending".to_owned()) detail="source-first assignment" />
                        <Metric label="Primary send p95" value=move || contrib.get().and_then(|s| s.runtime.relay_session.stages.primary_source_send.percentile_us(95)).map(format_duration_us).unwrap_or_else(|| "pending".to_owned()) detail="per source symbol" />
                        <Metric label="Emission deadlines" value=move || contrib.get().map(|s| format!("{} hit / {} miss", s.runtime.relay_session.deadline_hits.unwrap_or(0), s.runtime.relay_session.deadline_misses.unwrap_or(0))).unwrap_or_else(|| "pending".to_owned()) detail="complete symbol plan" />
                    </div>
                </section>

                <section class="data-panel">
                    <PanelTitle title="Edge recovery, failover & warm replay" detail="Reconstructed source deficits, promotion readiness, and integrity" />
                    <div class="raptor-grid-compact">
                        <Metric label="Decoded objects" value=move || edge.get().map(|s| s.relay_session.decoded_objects.to_string()).unwrap_or_else(|| "—".to_owned()) detail="verified completions" />
                        <Metric label="FEC-recovered" value=move || edge.get().map(|s| format!("{} obj / {} sym", s.relay_session.fec_recovered_objects, s.relay_session.fec_recovered_source_symbols)).unwrap_or_else(|| "—".to_owned()) detail="reconstructed deficits" />
                        <Metric label="Publish → edge p95" value=move || edge.get().and_then(|s| s.relay_session.publication_to_available_percentile_us(95)).map(format_duration_us).unwrap_or_else(|| "pending".to_owned()) detail="verified cache availability" />
                        <Metric label="Relay processing p95" value=move || edge.get().and_then(|s| s.relay_session.processing_percentile_us(95)).map(format_duration_us).unwrap_or_else(|| "pending".to_owned()) detail="per datagram receive path" />
                        <Metric label="Failover state" value=move || edge.get().filter(|s| s.relay_session.failover_controller_enabled > 0).map(|s| nonempty_owned(s.relay_session.failover_controller_state, "arming")).unwrap_or_else(|| "pending".to_owned()) detail="automatic warm promotion" />
                        <Metric label="Primary / warm age" value=move || edge.get().filter(|s| s.relay_session.failover_controller_enabled > 0).map(|s| format!("{} / {}", format_age_ms(s.relay_session.failover_primary_source_age_ms), format_age_ms(s.relay_session.failover_secondary_repair_age_ms))).unwrap_or_else(|| "pending".to_owned()) detail="detector readiness inputs" />
                        <Metric label="Warm source buffer" value=move || edge.get().map(|s| format!("{} dg / {}", s.relay_session.warm_source_buffered_datagrams, format_bytes(s.relay_session.warm_source_buffered_bytes))).unwrap_or_else(|| "—".to_owned()) detail="retained for promotion" />
                        <Metric label="Epoch activation max" value=move || edge.get().and_then(|status| status.publication.canonical_epoch_activation_delay_us).map(format_duration_us).unwrap_or_else(|| "pending".to_owned()) detail="incarnation → first object" />
                        <Metric label="Expired / rejected" value=move || edge.get().map(|s| format!("{} / {}", s.relay_session.expired_objects, s.relay_session.datagrams_rejected)).unwrap_or_else(|| "—".to_owned()) detail="bounded receive integrity" />
                    </div>
                    <div class="drop-strip">
                        <span>{move || edge.get().map(|s| format!("{} auth", s.relay_session.authentication_drops)).unwrap_or_else(|| "— auth".to_owned())}</span>
                        <span>{move || edge.get().map(|s| format!("{} conflicts", s.relay_session.conflict_drops)).unwrap_or_else(|| "— conflicts".to_owned())}</span>
                        <span>{move || edge.get().map(|s| format!("{} deadline", s.relay_session.deadline_drops)).unwrap_or_else(|| "— deadline".to_owned())}</span>
                        <span>{move || edge.get().map(|s| format!("{} duplicates", s.relay_session.duplicate_datagrams)).unwrap_or_else(|| "— duplicates".to_owned())}</span>
                        <span>{move || edge.get().map(|s| format!("{} auth / {} ctrl sessions", s.relay_session.authenticated_sessions, s.relay_session.controlled_sessions)).unwrap_or_else(|| "trust pending".to_owned())}</span>
                        <span>{move || edge.get().map(|s| format!("{} promotions / {} demotions", s.relay_session.failover_promotions, s.relay_session.failover_demotions)).unwrap_or_else(|| "failover pending".to_owned())}</span>
                    </div>
                </section>
            </div>
        }
    }

    #[component]
    fn Metric<V>(label: &'static str, value: V, detail: &'static str) -> impl IntoView
    where
        V: Fn() -> String + Send + Sync + 'static,
    {
        view! {
            <article class="metric-card">
                <span>{label}</span>
                <strong>{value}</strong>
                <small>{detail}</small>
            </article>
        }
    }

    #[component]
    fn TelemetryTransportPanel(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <section class="data-panel">
                <PanelTitle title="Global telemetry collection" detail="One elected fleet poller; followers copy the canonical snapshot" />
                <div class="telemetry-grid">
                    <Metric label="Mode" value=move || edge.get().map(|s| nonempty_owned(s.orchestration.telemetry_collection.mode, "pending")).unwrap_or_else(|| "pending".to_owned()) detail="collector transport" />
                    <Metric label="Fleet pollers" value=move || edge.get().map(|s| if s.orchestration.telemetry_collection.single_fleet_poller { "1 elected" } else { "unverified" }.to_owned()).unwrap_or_else(|| "pending".to_owned()) detail="duplicate polling guard" />
                    <Metric label="Sources current" value=move || edge.get().map(|s| format!("{} / {}", s.orchestration.telemetry_collection.sources_current, s.orchestration.telemetry_collection.sources_expected)).unwrap_or_else(|| "—".to_owned()) detail="latest canonical snapshot" />
                    <Metric label="Sources stale" value=move || edge.get().map(|s| s.orchestration.telemetry_collection.sources_stale.to_string()).unwrap_or_else(|| "—".to_owned()) detail="requires operator attention" />
                    <Metric label="Snapshot endpoint" value=move || edge.get().and_then(|s| s.orchestration.telemetry_collection.snapshot_endpoint).unwrap_or_else(|| "pending".to_owned()) detail="current collector API" />
                    <Metric label="Legacy FEC publishers" value=move || edge.get().map(|s| s.orchestration.telemetry_fec.publisher_targets.to_string()).unwrap_or_else(|| "—".to_owned()) detail="must remain zero in elected mode" />
                </div>
            </section>
        }
    }

    #[component]
    fn LatencyPanel(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <div class="performance-grid">
                <section class="data-panel latency-panel">
                    <PanelTitle title="Contributor stage histograms" detail="Cumulative processing time; p50/p95/p99" />
                    <div class="latency-stack">
                        <LatencyRow label="Ingest → relay" histogram=move || contrib.get().map(|s| contributor_latency(&s).clone()).unwrap_or_default() />
                        <LatencyRow label="Media encode wait" histogram=move || contrib.get().map(|s| s.runtime.mesh_forward.media_stages.encode_wait).unwrap_or_default() />
                        <LatencyRow label="Media encode" histogram=move || contrib.get().map(|s| s.runtime.mesh_forward.media_stages.encode).unwrap_or_default() />
                        <LatencyRow label="Media send" histogram=move || contrib.get().map(|s| s.runtime.mesh_forward.media_stages.send).unwrap_or_default() />
                        <LatencyRow label="Media telemetry" histogram=move || contrib.get().map(|s| s.runtime.mesh_forward.media_stages.telemetry).unwrap_or_default() />
                        <LatencyRow label="Stream encode wait" histogram=move || contrib.get().map(|s| s.runtime.mesh_forward.stream_stages.encode_wait).unwrap_or_default() />
                        <LatencyRow label="Stream send" histogram=move || contrib.get().map(|s| s.runtime.mesh_forward.stream_stages.send).unwrap_or_default() />
                    </div>
                </section>
                <section class="data-panel latency-panel">
                    <PanelTitle title="Relay and playback latency" detail="Publication-to-cache availability plus LL-HLS response handling" />
                    <div class="latency-stack">
                        <RelayProcessingRows edge />
                        <RelayAvailabilityRows edge />
                        <EdgeLatencyRows edge />
                    </div>
                    <div class="clock-strip">
                        <div class="clock-item">
                            <span>"Source epoch"</span>
                            <strong>{move || contrib.get().and_then(|s| s.mesh.media_object_source_epoch).map(|epoch| epoch.to_string()).unwrap_or_else(|| "pending".to_owned())}</strong>
                        </div>
                        <div class="clock-item">
                            <span>"Media-object clock"</span>
                            <strong>{move || contrib.get().map(|s| nonempty_owned(s.mesh.media_object_clock_id, "pending")).unwrap_or_else(|| "pending".to_owned())}</strong>
                        </div>
                        <div class="clock-item">
                            <span>"Confidence"</span>
                            <strong>{move || contrib.get().map(|s| nonempty_owned(s.mesh.media_object_clock_confidence, "pending")).unwrap_or_else(|| "pending".to_owned())}</strong>
                        </div>
                        <div class="clock-item">
                            <span>"Estimated error"</span>
                            <strong>{move || contrib.get().map(|s| format!("±{} ms", s.mesh.media_object_clock_estimated_error_ms)).unwrap_or_else(|| "pending".to_owned())}</strong>
                        </div>
                    </div>
                </section>
            </div>
        }
    }

    #[component]
    fn LatencyBar(
        p50: Option<u64>,
        p95: Option<u64>,
        p99: Option<u64>,
        scale_max_us: u64,
    ) -> impl IntoView {
        let w50 = latency_bar_percent(p50, scale_max_us);
        let w95 = latency_bar_percent(p95, scale_max_us).max(w50);
        let w99 = latency_bar_percent(p99, scale_max_us).max(w95);
        view! {
            <div class="latency-bar-track" aria-hidden="true">
                <span class="latency-bar-p99" style=format!("width:{w99:.1}%")></span>
                <span class="latency-bar-p95" style=format!("width:{w95:.1}%")></span>
                <span class="latency-bar-p50" style=format!("width:{w50:.1}%")></span>
            </div>
        }
    }

    #[component]
    fn LatencyRow<H>(label: &'static str, histogram: H) -> impl IntoView
    where
        H: Fn() -> DurationHistogram + Clone + Send + Sync + 'static,
    {
        let histogram = StoredValue::new(histogram);
        view! {
            <article class="latency-row">
                <p>{label}</p>
                {move || {
                    let h = histogram.get_value()();
                    view! {
                        <LatencyBar
                            p50=h.percentile_us(50)
                            p95=h.percentile_us(95)
                            p99=h.percentile_us(99)
                            scale_max_us=10_000
                        />
                    }
                }}
                <div class="latency-pct p50"><span>"p50"</span><strong>{move || format_optional_duration(histogram.get_value()().percentile_us(50))}</strong></div>
                <div class="latency-pct p95"><span>"p95"</span><strong>{move || format_optional_duration(histogram.get_value()().percentile_us(95))}</strong></div>
                <div class="latency-pct p99"><span>"p99"</span><strong>{move || format_optional_duration(histogram.get_value()().percentile_us(99))}</strong></div>
            </article>
        }
    }

    #[component]
    fn RelayProcessingRows(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <For
                each=move || edge.with(|status| {
                    status
                        .as_ref()
                        .map(bounded_relay_nodes)
                        .unwrap_or_default()
                })
                key=|node| format!("relay-processing:{}:{}", node.node_id, node.region)
                let(node)
            >
                <RelayProcessingRow node />
            </For>
            {move || edge.with(|status| status.as_ref().is_some_and(|status| bounded_relay_nodes(status).iter().all(|node| node.relay_session.processing_duration_count == 0))).then(|| view! {
                <p class="awaiting">"Relay processing latency is waiting for received media datagrams."</p>
            })}
        }
    }

    #[component]
    fn RelayProcessingRow(node: RelayNodeSession) -> impl IntoView {
        let relay = node.relay_session;
        let label = format!(
            "{} · {} relay processing",
            nonempty_owned(node.node_id, "relay"),
            nonempty_owned(node.region, "region pending")
        );
        let p50 = relay.processing_percentile_us(50);
        let p95 = relay.processing_percentile_us(95);
        let p99 = relay.processing_percentile_us(99);
        let class = if p95.is_some_and(|duration_us| duration_us > 1_000) {
            "latency-row attention"
        } else {
            "latency-row"
        };
        view! {
            <article class=class>
                <p>{label}</p>
                <LatencyBar p50 p95 p99 scale_max_us=5_000 />
                <div class="latency-pct p50"><span>"p50"</span><strong>{format_optional_duration(p50)}</strong></div>
                <div class="latency-pct p95"><span>"p95"</span><strong>{format_optional_duration(p95)}</strong></div>
                <div class="latency-pct p99"><span>"p99"</span><strong>{format_optional_duration(p99)}</strong></div>
            </article>
        }
    }

    #[component]
    fn RelayAvailabilityRows(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <For
                each=move || edge.with(|status| {
                    status
                        .as_ref()
                        .map(bounded_relay_nodes)
                        .unwrap_or_default()
                })
                key=|node| format!("relay-availability:{}:{}", node.node_id, node.region)
                let(node)
            >
                <RelayAvailabilityRow node />
            </For>
            {move || edge.with(|status| status.as_ref().is_some_and(|status| bounded_relay_nodes(status).iter().all(|node| node.relay_session.publication_to_available_count == 0))).then(|| view! {
                <p class="awaiting">"Publication-to-cache latency is waiting for clock-qualified canonical media."</p>
            })}
        }
    }

    #[component]
    fn RelayAvailabilityRow(node: RelayNodeSession) -> impl IntoView {
        let relay = node.relay_session;
        let label = format!(
            "{} · {} publish → available",
            nonempty_owned(node.node_id, "relay"),
            nonempty_owned(node.region, "region pending")
        );
        let p50 = relay.publication_to_available_percentile_us(50);
        let p95 = relay.publication_to_available_percentile_us(95);
        let p99 = relay.publication_to_available_percentile_us(99);
        view! {
            <article class="latency-row">
                <p>{label}</p>
                <LatencyBar p50 p95 p99 scale_max_us=250_000 />
                <div class="latency-pct p50"><span>"p50"</span><strong>{format_optional_duration(p50)}</strong></div>
                <div class="latency-pct p95"><span>"p95"</span><strong>{format_optional_duration(p95)}</strong></div>
                <div class="latency-pct p99"><span>"p99"</span><strong>{format_optional_duration(p99)}</strong></div>
            </article>
        }
    }

    #[component]
    fn EdgeLatencyRows(edge: ReadSignal<Option<MeshStatus>>) -> impl IntoView {
        view! {
            <For
                each=move || edge.get().map(|status| bounded_edges(&status).into_iter().take(8).collect::<Vec<_>>()).unwrap_or_default()
                key=|service| format!("{}:{}", service.node_id, service.region)
                let(service)
            >
                <EdgeLatencyRow service />
            </For>
            {move || edge.get().is_some_and(|status| status.edge_services.is_empty()).then(|| view! {
                <p class="awaiting">"Playback-edge latency is waiting for its first LL-HLS response."</p>
            })}
        }
    }

    #[component]
    fn EdgeLatencyRow(service: EdgeService) -> impl IntoView {
        let label = format!(
            "{} · {} LL-HLS",
            nonempty_owned(service.node_id.clone(), "edge"),
            nonempty_owned(service.region.clone(), "region pending")
        );
        let p50 = service.percentile_us(50);
        let p95 = service.percentile_us(95);
        let p99 = service.percentile_us(99);
        let class = if service.response_errors > 0 {
            "latency-row attention"
        } else {
            "latency-row"
        };
        view! {
            <article class=class>
                <p>{label}</p>
                <LatencyBar p50 p95 p99 scale_max_us=25_000 />
                <div class="latency-pct p50"><span>"p50"</span><strong>{format_optional_duration(p50)}</strong></div>
                <div class="latency-pct p95"><span>"p95"</span><strong>{format_optional_duration(p95)}</strong></div>
                <div class="latency-pct p99"><span>"p99"</span><strong>{format_optional_duration(p99)}</strong></div>
            </article>
        }
    }

    #[component]
    fn AlertActivity(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        let (severity_filter, set_severity_filter) = signal("all");
        let (source_filter, set_source_filter) = signal("all");
        let (search_text, set_search_text) = signal(String::new());

        let filter_event = move |event: &OperationalEvent| {
            let sev = severity_filter.get();
            let src = source_filter.get();
            let needle = search_text.get().trim().to_ascii_lowercase();
            let tone = state_tone(&event.level);
            let sev_ok = match sev {
                "error" => tone == "error",
                "warn" => tone == "warn",
                "info" => tone != "error" && tone != "warn",
                _ => true,
            };
            let src_ok = match src {
                "contributor" => matches!(event.source, EventSource::Contributor),
                "delivery" => matches!(event.source, EventSource::Delivery),
                _ => true,
            };
            let text_ok = needle.is_empty()
                || event.code.to_ascii_lowercase().contains(&needle)
                || event.message.to_ascii_lowercase().contains(&needle)
                || event
                    .context
                    .as_deref()
                    .is_some_and(|ctx| ctx.to_ascii_lowercase().contains(&needle));
            sev_ok && src_ok && text_ok
        };

        view! {
            <div class="page-view">
                <div class="table-toolbar">
                    <div class="filter-pills" role="group" aria-label="Filter severity">
                        <button
                            class=move || if severity_filter.get() == "all" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_severity_filter.set("all")
                        >"All levels"</button>
                        <button
                            class=move || if severity_filter.get() == "error" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_severity_filter.set("error")
                        >"Errors"</button>
                        <button
                            class=move || if severity_filter.get() == "warn" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_severity_filter.set("warn")
                        >"Warnings"</button>
                        <button
                            class=move || if severity_filter.get() == "info" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_severity_filter.set("info")
                        >"Info"</button>
                    </div>
                    <div class="filter-pills" role="group" aria-label="Filter source">
                        <button
                            class=move || if source_filter.get() == "all" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_source_filter.set("all")
                        >"All sources"</button>
                        <button
                            class=move || if source_filter.get() == "contributor" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_source_filter.set("contributor")
                        >"Contributor"</button>
                        <button
                            class=move || if source_filter.get() == "delivery" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_source_filter.set("delivery")
                        >"Delivery"</button>
                    </div>
                    <input
                        class="search-input"
                        type="search"
                        placeholder="Search alerts and events…"
                        prop:value=move || search_text.get()
                        on:input=move |event| set_search_text.set(event_target_value(&event))
                    />
                </div>
                <div class="event-grid">
                    <section class="data-panel event-panel">
                        <PanelTitle title="Active alerts" detail="Latest bounded health signals" />
                        <EventList
                            events=move || operational_alerts(contrib.get().as_ref(), edge.get().as_ref()).into_iter().filter(filter_event).collect()
                            empty="No matching active alerts."
                        />
                    </section>
                    <section class="data-panel event-panel">
                        <PanelTitle title="Recent activity" detail="Unified election, ingest, and transport timeline" />
                        <EventList
                            events=move || operational_activity(contrib.get().as_ref(), edge.get().as_ref()).into_iter().filter(filter_event).collect()
                            empty="No matching service activity."
                        />
                    </section>
                </div>
            </div>
        }
    }

    #[component]
    fn EventList<E>(events: E, empty: &'static str) -> impl IntoView
    where
        E: Fn() -> Vec<OperationalEvent> + Clone + Send + Sync + 'static,
    {
        let events = StoredValue::new(events);
        view! {
            <div class="event-list">
                <For
                    each=move || events.get_value()()
                    key=|event| format!("{}:{}:{}", event.source.label(), event.code, event.seen_unix_ms)
                    let(event)
                >
                    <EventRow event />
                </For>
                {move || events.get_value()().is_empty().then(|| view! { <p class="awaiting">{empty}</p> })}
            </div>
        }
    }

    #[component]
    fn EventRow(event: OperationalEvent) -> impl IntoView {
        let source_class = match event.source {
            EventSource::Contributor => "contributor",
            EventSource::Delivery => "delivery",
        };
        view! {
            <article class=format!("event-row {} {}", state_tone(&event.level), source_class)>
                <div class="event-meta">
                    <span>{event.source.label()}</span>
                    <b>{humanize_code(&event.code)}</b>
                    <time>{format_event_time(event.seen_unix_ms)}</time>
                </div>
                <p>{event.message}</p>
                <small>{format!("{} occurrence{}{}", event.count, if event.count == 1 { "" } else { "s" }, event.context.map(|context| format!(" · {context}")).unwrap_or_default())}</small>
            </article>
        }
    }

    #[component]
    fn PanelTitle(title: &'static str, detail: &'static str) -> impl IntoView {
        view! { <header class="panel-title"><h3>{title}</h3><span>{detail}</span></header> }
    }

    #[component]
    fn StatePill(state: String) -> impl IntoView {
        let tone = state_tone(&state);
        view! { <span class=format!("state-pill {tone}")>{state}</span> }
    }

    #[component]
    fn AwaitedTelemetry(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
    ) -> impl IntoView {
        view! {
            <section class="awaited">
                <div><p>"MISSING TELEMETRY"</p><h2>"Fields not reported by the current services"</h2></div>
                <ul>
                    {move || {
                        let delivery = effective_delivery(edge.get().as_ref());
                        (delivery.delivery_class.is_none() || delivery.generation.is_none() || delivery.fabric_label().is_none())
                            .then(|| view! { <li>"Delivery class, fabric, generation, and installed route state"</li> })
                    }}
                    {move || {
                        let delivery = effective_delivery(edge.get().as_ref());
                        (delivery.primary.as_ref().and_then(|lane| lane.node_id.as_ref()).is_none()
                            || delivery.secondary.as_ref().and_then(|lane| lane.node_id.as_ref()).is_none()
                            || delivery.path_stretch.is_none())
                            .then(|| view! { <li>"Parent identities, failure-domain diversity, RTT, jitter, loss, and path stretch"</li> })
                    }}
                    {move || contrib.get().is_some_and(|s| s.runtime.relay_session.deadline_hits.is_none() || s.runtime.relay_session.deadline_misses.is_none()).then(|| view! { <li>"Per-object deadline hit/miss and sender expiry totals"</li> })}
                    {move || {
                        let contributor_publication = contrib.get().map(|status| status.publication).unwrap_or_default();
                        let edge_publication = edge.get().map(|status| status.publication).unwrap_or_default();
                        (contributor_publication.contiguous_object.is_none() || contributor_publication.gap_count.is_none() || edge_publication.contiguous_object.is_none() || edge_publication.gap_count.is_none())
                            .then(|| view! { <li>"Contiguous publication watermarks and known-gap totals"</li> })
                    }}
                    {move || contrib.get().is_some_and(|s| s.runtime.protocols.iter().all(|protocol| protocol.last_seen_age_ms.is_none())).then(|| view! { <li>"Per-session RTT, jitter, loss, reconnect, and end-reason telemetry"</li> })}
                </ul>
            </section>
        }
    }

    fn route_rows(edge: Option<&MeshStatus>) -> Vec<DeliverySnapshot> {
        if let Some(status) = edge.filter(|status| !status.routes.is_empty()) {
            return status.routes.iter().take(12).cloned().collect();
        }
        let delivery = effective_delivery(edge);
        delivery
            .has_assignment()
            .then_some(delivery)
            .into_iter()
            .collect()
    }

    fn route_lane_compact(lane: Option<&RouteLane>) -> String {
        lane.map(|lane| {
            [
                lane.node_id.as_deref(),
                lane.target.as_deref(),
                lane.carrier.as_deref(),
                lane.state.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
        })
        .filter(|summary| !summary.is_empty())
        .unwrap_or_else(|| "pending".to_owned())
    }

    fn protocol_runtime(status: &ContribStatus, protocol: &str) -> Option<ProtocolRuntime> {
        status
            .runtime
            .protocols
            .iter()
            .find(|runtime| runtime.protocol.eq_ignore_ascii_case(protocol))
            .cloned()
    }

    fn listener_detail(listener: &ListenerStatus) -> String {
        nonempty_owned(
            [
                listener.backend.as_deref(),
                listener.profile.as_deref(),
                listener.flow_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · "),
            "standard listener",
        )
    }

    fn codec_summary(
        video_codec: &Option<String>,
        width: Option<u64>,
        height: Option<u64>,
        audio_codec: &Option<String>,
    ) -> String {
        let video = video_codec.as_deref().map(|codec| match (width, height) {
            (Some(width), Some(height)) => format!("{codec} {width}×{height}"),
            _ => codec.to_owned(),
        });
        nonempty_owned(
            [video, audio_codec.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" + "),
            "codec pending",
        )
    }

    fn edge_stream_state(stale: Option<bool>, lag: Option<u64>) -> String {
        if stale == Some(true) {
            "stale".to_owned()
        } else if lag.is_some_and(|value| value > 0) {
            "lagging".to_owned()
        } else if stale == Some(false) {
            "current".to_owned()
        } else {
            "telemetry pending".to_owned()
        }
    }

    fn current_page() -> Page {
        let hash = web_sys::window()
            .and_then(|window| window.location().hash().ok())
            .unwrap_or_default();
        Page::from_hash(&hash)
    }

    fn document_is_visible() -> bool {
        web_sys::window()
            .and_then(|window| window.document())
            .is_none_or(|document| document.visibility_state() != web_sys::VisibilityState::Hidden)
    }

    fn contrib_counter_sample(status: &ContribStatus, at_unix_ms: u64) -> ContribCounters {
        let protocol_bytes = status
            .runtime
            .protocols
            .iter()
            .fold(0_u64, |total, protocol| {
                total.saturating_add(protocol.bytes)
            });
        let input_bytes = if protocol_bytes > 0 {
            protocol_bytes
        } else {
            status
                .runtime
                .media_access_units
                .payload_bytes
                .max(status.runtime.raw_http.bytes)
                .max(status.runtime.mpeg_ts.bytes)
                .max(status.runtime.rtmp.bytes)
        };
        ContribCounters {
            at_unix_ms,
            input_bytes,
            relay_bytes: status
                .runtime
                .relay_session
                .source_datagram_bytes
                .saturating_add(status.runtime.relay_session.repair_datagram_bytes),
        }
    }

    fn edge_counter_sample(status: &MeshStatus, at_unix_ms: u64) -> EdgeCounters {
        EdgeCounters {
            at_unix_ms,
            delivery_bytes: status.edge_services.iter().fold(0_u64, |total, service| {
                total.saturating_add(service.bytes_served)
            }),
            decoded_objects: status.relay_session.decoded_objects,
        }
    }

    fn record_rate_history(history: &mut Vec<TrafficRates>, sample: TrafficRates) {
        if sample.input_bps.is_none()
            && sample.relay_bps.is_none()
            && sample.delivery_bps.is_none()
            && sample.objects_per_second.is_none()
        {
            return;
        }
        if let Some(last) = history
            .last_mut()
            .filter(|last| sample.at_unix_ms.saturating_sub(last.at_unix_ms) < 1_000)
        {
            *last = sample;
        } else {
            history.push(sample);
        }
        if history.len() > RATE_HISTORY_POINTS {
            history.drain(..history.len() - RATE_HISTORY_POINTS);
        }
    }

    fn format_rate(metric: RateMetric, value: Option<f64>) -> String {
        let Some(value) = value.filter(|value| value.is_finite() && *value >= 0.0) else {
            return "collecting".to_owned();
        };
        if matches!(metric, RateMetric::Objects) {
            if value >= 100.0 {
                format!("{value:.0}/s")
            } else {
                format!("{value:.1}/s")
            }
        } else {
            format_throughput_bps(value)
        }
    }

    fn format_throughput_bps(value: f64) -> String {
        if value >= 1_000_000_000.0 {
            format!("{:.2} Gbit/s", value / 1_000_000_000.0)
        } else if value >= 1_000_000.0 {
            format!("{:.2} Mbit/s", value / 1_000_000.0)
        } else if value >= 1_000.0 {
            format!("{:.2} Kbit/s", value / 1_000.0)
        } else {
            format!("{value:.0} bit/s")
        }
    }

    fn sparkline_points(history: &[TrafficRates], metric: RateMetric) -> Vec<(f64, f64)> {
        let values = history
            .iter()
            .filter_map(|sample| metric.value(sample))
            .filter(|value| value.is_finite() && *value >= 0.0)
            .collect::<Vec<_>>();
        if values.len() < 2 {
            return Vec::new();
        }
        let min_val = values.iter().copied().fold(f64::INFINITY, f64::min);
        let max_val = values.iter().copied().fold(0.0_f64, f64::max);
        let floor = (min_val * 0.86).max(0.0);
        let ceiling = (max_val * 1.05).max(floor + 1.0);
        let span = (ceiling - floor).max(1.0);
        let denominator = (values.len() - 1) as f64;
        values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let x = index as f64 * 240.0 / denominator;
                let norm = ((value - floor) / span).clamp(0.0, 1.0);
                let y = 48.0 - (norm * 40.0);
                (x, y)
            })
            .collect()
    }

    fn sparkline_path(history: &[TrafficRates], metric: RateMetric) -> String {
        let points = sparkline_points(history, metric);
        if points.len() < 2 {
            return String::new();
        }
        points
            .iter()
            .enumerate()
            .map(|(index, (x, y))| format!("{} {x:.2} {y:.2}", if index == 0 { "M" } else { "L" }))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn sparkline_area_path(history: &[TrafficRates], metric: RateMetric) -> String {
        let line = sparkline_path(history, metric);
        if line.is_empty() {
            return String::new();
        }
        format!("{line} L 240.00 54.00 L 0.00 54.00 Z")
    }

    fn sparkline_last_point(history: &[TrafficRates], metric: RateMetric) -> Option<(f64, f64)> {
        sparkline_points(history, metric).into_iter().last()
    }

    fn latency_bar_percent(duration_us: Option<u64>, scale_max_us: u64) -> f64 {
        let Some(us) = duration_us else {
            return 0.0;
        };
        if scale_max_us == 0 {
            return 0.0;
        }
        ((us as f64 / scale_max_us as f64) * 100.0).clamp(3.0, 100.0)
    }

    fn network_links(status: &MeshStatus) -> Vec<NetworkLink> {
        let nodes = bounded_nodes(status);
        status
            .topology_links
            .iter()
            .take(64)
            .enumerate()
            .filter_map(|(index, link)| {
                let from = nodes
                    .iter()
                    .find(|node| node.node_id == link.from_node_id)?;
                let to = nodes.iter().find(|node| node.node_id == link.to_node_id)?;
                if from.node_id == to.node_id {
                    return None;
                }
                let path = map_link_path(from, to, &link.role)?;
                Some(NetworkLink {
                    key: format!(
                        "{}:{}:{}:{}:{}",
                        link.role,
                        from.node_id,
                        to.node_id,
                        link.generation.unwrap_or_default(),
                        index
                    ),
                    from: from.clone(),
                    to: to.clone(),
                    role: nonempty_owned(link.role.clone(), "Topology link"),
                    state: link.state.clone(),
                    tone: worst_tone(
                        state_tone(&link.state),
                        worst_tone(node_health_tone(status, from), node_health_tone(status, to)),
                    ),
                    throughput_bps: link.throughput_bps,
                    rtt_us: link.rtt_us,
                    rtt_ms: link.rtt_ms,
                    jitter_ms: link.jitter_ms,
                    loss_percent: link.loss_percent,
                    sample_count: link.sample_count,
                    observed_unix_ms: link.observed_unix_ms,
                    reporting: nonempty_owned(link.reporting.clone(), "unreported"),
                    generation: link.generation,
                    path,
                })
            })
            .collect()
    }

    fn format_map_node_scale(status: &MeshStatus) -> String {
        let shown = map_clusters(status)
            .iter()
            .map(|cluster| cluster.nodes.len())
            .sum::<usize>();
        let total = status.nodes.len().max(status.aggregate.node_count);
        format!("{shown} / {total}")
    }

    fn cloud_region_location(region: &str) -> Option<CloudRegionLocation> {
        let region = region.trim().to_ascii_lowercase();
        match region.as_str() {
            "canadaeast" => Some(CloudRegionLocation {
                label: "Canada East",
                provider: "Azure",
                latitude: 46.8139,
                longitude: -71.2080,
            }),
            "centralus" => Some(CloudRegionLocation {
                label: "Central US",
                provider: "Azure",
                latitude: 41.5868,
                longitude: -93.6250,
            }),
            "brazilsouth" => Some(CloudRegionLocation {
                label: "Brazil South",
                provider: "Azure",
                latitude: -23.5505,
                longitude: -46.6333,
            }),
            "eastasia" => Some(CloudRegionLocation {
                label: "East Asia",
                provider: "Azure",
                latitude: 22.3193,
                longitude: 114.1694,
            }),
            "australiasoutheast" => Some(CloudRegionLocation {
                label: "Australia Southeast",
                provider: "Azure",
                latitude: -37.8136,
                longitude: 144.9631,
            }),
            "koreacentral" => Some(CloudRegionLocation {
                label: "Korea Central",
                provider: "Azure",
                latitude: 37.5665,
                longitude: 126.9780,
            }),
            "gb-lon" | "eu-west" | "europe-west2" => Some(CloudRegionLocation {
                label: "London",
                provider: "Linode",
                latitude: 51.5074,
                longitude: -0.1278,
            }),
            "nl-ams" | "europe-west4" => Some(CloudRegionLocation {
                label: "Amsterdam",
                provider: "Linode",
                latitude: 52.3676,
                longitude: 4.9041,
            }),
            "de-fra-2" | "eu-central" => Some(CloudRegionLocation {
                label: "Frankfurt",
                provider: "Linode",
                latitude: 50.1109,
                longitude: 8.6821,
            }),
            "fr-par" => Some(CloudRegionLocation {
                label: "Paris",
                provider: "Linode",
                latitude: 48.8566,
                longitude: 2.3522,
            }),
            "se-sto" => Some(CloudRegionLocation {
                label: "Stockholm",
                provider: "Linode",
                latitude: 59.3293,
                longitude: 18.0686,
            }),
            "it-mil" => Some(CloudRegionLocation {
                label: "Milan",
                provider: "Linode",
                latitude: 45.4642,
                longitude: 9.1900,
            }),
            "es-mad" => Some(CloudRegionLocation {
                label: "Madrid",
                provider: "Linode",
                latitude: 40.4168,
                longitude: -3.7038,
            }),
            "us-east" => Some(CloudRegionLocation {
                label: "New York",
                provider: "Linode",
                latitude: 40.7128,
                longitude: -74.0060,
            }),
            "us-ord" => Some(CloudRegionLocation {
                label: "Chicago",
                provider: "Linode",
                latitude: 41.8781,
                longitude: -87.6298,
            }),
            "us-mia" => Some(CloudRegionLocation {
                label: "Miami",
                provider: "Linode",
                latitude: 25.7617,
                longitude: -80.1918,
            }),
            "us-central" => Some(CloudRegionLocation {
                label: "Dallas",
                provider: "Linode",
                latitude: 32.7767,
                longitude: -96.7970,
            }),
            "us-lax" => Some(CloudRegionLocation {
                label: "Los Angeles",
                provider: "Linode",
                latitude: 34.0522,
                longitude: -118.2437,
            }),
            "us-west" => Some(CloudRegionLocation {
                label: "Fremont",
                provider: "Linode",
                latitude: 37.5485,
                longitude: -121.9886,
            }),
            "us-sea" => Some(CloudRegionLocation {
                label: "Seattle",
                provider: "Linode",
                latitude: 47.6062,
                longitude: -122.3321,
            }),
            "ca-central" => Some(CloudRegionLocation {
                label: "Toronto",
                provider: "Linode",
                latitude: 43.6532,
                longitude: -79.3832,
            }),
            "br-gru" => Some(CloudRegionLocation {
                label: "São Paulo",
                provider: "Linode",
                latitude: -23.5505,
                longitude: -46.6333,
            }),
            "ap-northeast" | "japaneast" => Some(CloudRegionLocation {
                label: "Tokyo",
                provider: "Linode",
                latitude: 35.6762,
                longitude: 139.6503,
            }),
            "ap-south" => Some(CloudRegionLocation {
                label: "Singapore",
                provider: "Linode",
                latitude: 1.3521,
                longitude: 103.8198,
            }),
            "ap-west" => Some(CloudRegionLocation {
                label: "Mumbai",
                provider: "Linode",
                latitude: 19.0760,
                longitude: 72.8777,
            }),
            "ap-southeast" | "australiaeast" => Some(CloudRegionLocation {
                label: "Sydney",
                provider: "Linode",
                latitude: -33.8688,
                longitude: 151.2093,
            }),
            _ => None,
        }
    }

    fn reported_node_coordinates(node: &EdgeNode) -> Option<(f64, f64)> {
        let latitude = node.latitude?;
        let longitude = node.longitude?;
        (latitude.is_finite()
            && longitude.is_finite()
            && (-90.0..=90.0).contains(&latitude)
            && (-180.0..=180.0).contains(&longitude))
        .then_some((latitude, longitude))
    }

    fn node_coordinates(node: &EdgeNode) -> Option<(f64, f64)> {
        cloud_region_location(&node.region)
            .map(|location| (location.latitude, location.longitude))
            .or_else(|| reported_node_coordinates(node))
    }

    fn node_location_label(node: &EdgeNode) -> String {
        cloud_region_location(&node.region)
            .map(|location| location.label.to_owned())
            .unwrap_or_else(|| nonempty_owned(node.region.clone(), "Location unreported"))
    }

    fn node_provider_label(node: &EdgeNode) -> String {
        if let Some(location) = cloud_region_location(&node.region) {
            return location.provider.to_owned();
        }
        match node.provider.trim().to_ascii_lowercase().as_str() {
            "azure" => "Azure".to_owned(),
            "gcp" | "google cloud" | "google-cloud" => "Google Cloud".to_owned(),
            "aws" | "amazon web services" => "AWS".to_owned(),
            "" => "unreported".to_owned(),
            _ => node.provider.clone(),
        }
    }

    fn project_node(node: &EdgeNode) -> Option<(f64, f64)> {
        let (latitude, longitude) = node_coordinates(node)?;
        Some((
            (longitude + 180.0) / 360.0 * 100.0,
            (90.0 - latitude) / 180.0 * 100.0,
        ))
    }

    fn map_link_path(from: &EdgeNode, to: &EdgeNode, role: &str) -> Option<String> {
        let (from_x, from_y) = project_node(from)?;
        let (to_x, to_y) = project_node(to)?;
        if (from_x - to_x).abs() < 0.01 && (from_y - to_y).abs() < 0.01 {
            let x = from_x * 10.0;
            let y = from_y * 5.0;
            let direction = if link_role_class(role) == "warm" {
                1.0
            } else {
                -1.0
            };
            return Some(format!(
                "M {:.2} {:.2} C {:.2} {:.2}, {:.2} {:.2}, {:.2} {:.2}",
                x - 16.0,
                y,
                x - 16.0,
                y + 34.0 * direction,
                x + 16.0,
                y + 34.0 * direction,
                x + 16.0,
                y
            ));
        }
        let from_x = from_x * 10.0;
        let from_y = from_y * 5.0;
        let to_x = to_x * 10.0;
        let to_y = to_y * 5.0;
        let dx = to_x - from_x;
        let dy = to_y - from_y;
        let distance = (dx * dx + dy * dy).sqrt().max(1.0);
        let bend = (distance * 0.12).clamp(10.0, 42.0);
        let direction = if link_role_class(role) == "warm" {
            -1.0
        } else {
            1.0
        };
        let control_x = (from_x + to_x) / 2.0 - dy / distance * bend * direction;
        let control_y = (from_y + to_y) / 2.0 + dx / distance * bend * direction;
        Some(format!(
            "M {from_x:.2} {from_y:.2} Q {control_x:.2} {control_y:.2} {to_x:.2} {to_y:.2}"
        ))
    }

    fn format_network_link_title(link: &NetworkLink) -> String {
        let mut details = vec![format!(
            "{}: {} ({}) to {} ({})",
            link.role,
            node_location_label(&link.from),
            link.from.node_id,
            node_location_label(&link.to),
            link.to.node_id,
        )];
        if let Some(rtt_ms) = link.rtt_ms {
            details.push(format!("RTT {rtt_ms:.1} ms"));
        } else if let Some(rtt_us) = link.rtt_us {
            details.push(format!("RTT {}", format_duration_us(rtt_us)));
        }
        if let Some(jitter_ms) = link.jitter_ms {
            details.push(format!("jitter {jitter_ms:.1} ms"));
        }
        if let Some(loss_percent) = link.loss_percent {
            details.push(format!("loss {loss_percent:.2}%"));
        }
        if let Some(throughput_bps) = link.throughput_bps {
            details.push(format!("throughput {}", format_bps(throughput_bps)));
        }
        if let Some(generation) = link.generation {
            details.push(format!("generation {generation}"));
        }
        details.join(" · ")
    }

    fn link_role_class(role: &str) -> &'static str {
        let role = role.to_ascii_lowercase();
        if role.contains("warm") || role.contains("secondary") || role.contains("repair") {
            "warm"
        } else if role.contains("control") {
            "control"
        } else {
            "primary"
        }
    }

    fn node_health_tone(status: &MeshStatus, node: &EdgeNode) -> &'static str {
        let snapshot_tone = match snapshot_age_ms(status.updated_unix_ms) {
            None => "error",
            Some(age) if age > SNAPSHOT_STALE_AFTER_MS => "warn",
            Some(_) => "healthy",
        };
        let node_tone = if status
            .telemetry
            .stale_nodes
            .iter()
            .any(|stale| stale.node_id == node.node_id)
        {
            "error"
        } else if node.draining {
            "warn"
        } else if node.node_id == status.node.node_id {
            relay_health_tone(&status.relay_session)
        } else if let Some(relay) = status
            .relay_nodes
            .iter()
            .find(|relay| relay.node_id == node.node_id)
        {
            relay_health_tone(&relay.relay_session)
        } else {
            "error"
        };
        worst_tone(snapshot_tone, node_tone)
    }

    fn node_health_label(status: &MeshStatus, node: &EdgeNode) -> &'static str {
        if status
            .telemetry
            .stale_nodes
            .iter()
            .any(|stale| stale.node_id == node.node_id)
        {
            return "Stale";
        }
        match snapshot_age_ms(status.updated_unix_ms) {
            None => return "Unavailable",
            Some(age) if age > SNAPSHOT_STALE_AFTER_MS => return "Stale",
            Some(_) => {}
        }
        match node_health_tone(status, node) {
            "error" => "Unavailable",
            "warn" => "Degraded",
            _ => "Healthy",
        }
    }

    fn node_snapshot_label(status: &MeshStatus, node: &EdgeNode) -> String {
        if let Some(stale) = status
            .telemetry
            .stale_nodes
            .iter()
            .find(|stale| stale.node_id == node.node_id)
        {
            return format!("stale {}", format_age(stale.age_ms));
        }
        node.updated_unix_ms
            .map(|updated| format_age(now_unix_ms().saturating_sub(updated)))
            .unwrap_or_else(|| {
                if node.node_id == status.node.node_id {
                    "current".to_owned()
                } else {
                    "age unreported".to_owned()
                }
            })
    }

    fn relay_health_tone(relay: &needletail_mission_control::RelayIngress) -> &'static str {
        let state = relay.failover_controller_state.to_ascii_lowercase();
        if relay.errors() > 0
            || state.contains("unavailable")
            || state.contains("failed")
            || state.contains("error")
        {
            "error"
        } else if state.contains("degraded") {
            "warn"
        } else {
            "healthy"
        }
    }

    fn worst_tone(left: &'static str, right: &'static str) -> &'static str {
        if left == "error" || right == "error" {
            "error"
        } else if left == "warn" || right == "warn" {
            "warn"
        } else {
            "healthy"
        }
    }

    fn map_clusters(status: &MeshStatus) -> Vec<MapCluster> {
        let mut clusters = Vec::<MapCluster>::new();
        for node in bounded_nodes(status) {
            let Some((latitude, longitude)) = node_coordinates(&node) else {
                continue;
            };
            let Some((left, top)) = project_node(&node) else {
                continue;
            };
            let key = format!("{latitude:.3}:{longitude:.3}");
            if let Some(cluster) = clusters.iter_mut().find(|cluster| cluster.key == key) {
                cluster.nodes.push(node);
            } else {
                clusters.push(MapCluster {
                    key,
                    nodes: vec![node],
                    left,
                    top,
                });
            }
        }
        clusters
    }

    fn same_node_location(left: &EdgeNode, right: &EdgeNode) -> bool {
        match (node_coordinates(left), node_coordinates(right)) {
            (Some((left_latitude, left_longitude)), Some((right_latitude, right_longitude))) => {
                (left_latitude - right_latitude).abs() < 0.001
                    && (left_longitude - right_longitude).abs() < 0.001
            }
            _ => false,
        }
    }

    fn format_node_coordinates(node: &EdgeNode) -> String {
        node_coordinates(node)
            .map(|(latitude, longitude)| format!("{latitude:.3}, {longitude:.3}"))
            .unwrap_or_else(|| "unreported".to_owned())
    }

    fn cluster_health_tone(status: &MeshStatus, cluster: &MapCluster) -> &'static str {
        cluster.nodes.iter().fold("healthy", |tone, node| {
            worst_tone(tone, node_health_tone(status, node))
        })
    }

    async fn fetch_mesh_snapshot(url: &str) -> Result<MeshStatus, String> {
        let controller = web_sys::AbortController::new()
            .map_err(|_| "feed request: browser abort control unavailable".to_owned())?;
        let signal = controller.signal();
        let abort_controller = controller.clone();
        let timeout = Timeout::new(FETCH_TIMEOUT_MS, move || abort_controller.abort());
        let response = Request::get(url)
            .header("accept", "application/json")
            .abort_signal(Some(&signal))
            .send()
            .await
            .map_err(|error| format!("feed request: {error}"))?;
        if !response.ok() {
            return Err(format!("feed returned HTTP {}", response.status()));
        }
        if let Some(length) = response.headers().get("content-length") {
            let length = length
                .parse::<usize>()
                .map_err(|_| "feed returned an invalid content-length".to_owned())?;
            if length > MAX_SNAPSHOT_BYTES {
                return Err(format!(
                    "snapshot exceeds the {} byte limit",
                    MAX_SNAPSHOT_BYTES
                ));
            }
        }
        let bytes = response
            .binary()
            .await
            .map_err(|error| format!("snapshot body: {error}"))?;
        if bytes.len() > MAX_SNAPSHOT_BYTES {
            return Err(format!(
                "snapshot exceeds the {} byte limit",
                MAX_SNAPSHOT_BYTES
            ));
        }
        let snapshot = serde_json::from_slice::<MeshStatus>(&bytes)
            .map_err(|error| format!("snapshot decode: {error}"))?;
        drop(timeout);
        if snapshot.schema != OPERATIONS_SNAPSHOT_SCHEMA {
            return Err(format!(
                "snapshot schema unsupported: expected {OPERATIONS_SNAPSHOT_SCHEMA}"
            ));
        }
        Ok(snapshot)
    }

    fn trust_label(trust: Option<&str>) -> &str {
        trust.unwrap_or("trust profile pending")
    }

    fn actionable_alert_count(contrib: Option<&ContribStatus>, edge: Option<&MeshStatus>) -> usize {
        operational_alerts(contrib, edge)
            .into_iter()
            .filter(|event| {
                matches!(
                    event.level.to_ascii_lowercase().as_str(),
                    "alert"
                        | "attention"
                        | "critical"
                        | "degraded"
                        | "emergency"
                        | "error"
                        | "fatal"
                        | "warn"
                        | "warning"
                )
            })
            .count()
    }

    fn effective_collector_lease_ms(
        collector: &OperationsCollectorStatus,
        snapshot_unix_ms: u64,
    ) -> Option<u64> {
        let snapshot_age_ms = snapshot_age_ms(snapshot_unix_ms)?;
        collector
            .lease_remaining_ms
            .map(|lease| lease.saturating_sub(snapshot_age_ms))
    }

    fn collector_is_current(collector: &OperationsCollectorStatus, snapshot_unix_ms: u64) -> bool {
        collector.has_committed_live_lease()
            && effective_collector_lease_ms(collector, snapshot_unix_ms)
                .is_some_and(|lease| lease > 0)
            && snapshot_age_ms(snapshot_unix_ms).is_some_and(|age| age <= SNAPSHOT_STALE_AFTER_MS)
    }

    fn verified_collector_node_id(
        collector: &OperationsCollectorStatus,
        snapshot_unix_ms: u64,
    ) -> Option<String> {
        collector_is_current(collector, snapshot_unix_ms)
            .then(|| collector.leader_node_id.clone())
            .flatten()
    }

    fn verified_collector_location(status: &MeshStatus) -> Option<String> {
        let node_id = verified_collector_node_id(
            &status.orchestration.collector,
            status.updated_unix_ms,
        )?;
        Some(
            status
                .nodes
                .iter()
                .find(|node| node.node_id == node_id)
                .map(node_location_label)
                .unwrap_or(node_id),
        )
    }

    fn collector_tone(
        collector: &OperationsCollectorStatus,
        snapshot_unix_ms: u64,
    ) -> &'static str {
        let effective_lease_ms = effective_collector_lease_ms(collector, snapshot_unix_ms);
        if !collector.reported() {
            "warn"
        } else if collector.quorum_healthy == Some(false) || effective_lease_ms == Some(0) {
            "error"
        } else if collector_is_current(collector, snapshot_unix_ms) {
            "healthy"
        } else {
            "warn"
        }
    }

    fn collector_state_label(
        collector: &OperationsCollectorStatus,
        snapshot_unix_ms: u64,
    ) -> String {
        let snapshot_age_ms = snapshot_age_ms(snapshot_unix_ms);
        let effective_lease_ms = effective_collector_lease_ms(collector, snapshot_unix_ms);
        if !collector.reported() {
            "Election telemetry unavailable".to_owned()
        } else if collector.quorum_healthy == Some(false) {
            "Quorum unavailable — collector fenced".to_owned()
        } else if effective_lease_ms == Some(0) {
            "Collector lease expired".to_owned()
        } else if snapshot_age_ms.is_none_or(|age| age > SNAPSHOT_STALE_AFTER_MS) {
            "Collector proof stale".to_owned()
        } else if !collector.has_committed_live_lease() {
            "Election proof incomplete".to_owned()
        } else {
            match collector.role.to_ascii_lowercase().as_str() {
                "leader" | "collector" => "Collecting global snapshots".to_owned(),
                "candidate" => "Election in progress".to_owned(),
                _ => collector
                    .leader_node_id
                    .as_ref()
                    .map(|leader| format!("Following {leader}"))
                    .unwrap_or_else(|| "Collector pending".to_owned()),
            }
        }
    }

    fn collector_detail(collector: &OperationsCollectorStatus) -> String {
        if !collector.reported() {
            return "The active feed does not expose quorum, lease, or fencing state.".to_owned();
        }
        let authority = nonempty_owned(collector.authority.clone(), "node quorum");
        let region = collector
            .leader_region
            .clone()
            .unwrap_or_else(|| "region unreported".to_owned());
        let change = collector
            .last_change_reason
            .clone()
            .unwrap_or_else(|| "leadership reason unreported".to_owned());
        let changed = collector
            .last_leadership_change_unix_ms
            .map(format_event_time)
            .unwrap_or_else(|| "change time unreported".to_owned());
        format!("{authority} · {region} · {change} · {changed}")
    }

    fn format_collector_quorum(collector: &OperationsCollectorStatus) -> String {
        match (
            collector.quorum_healthy,
            collector.voters_online,
            collector.voters_total,
        ) {
            (Some(healthy), Some(online), Some(total)) => format!(
                "{online}/{total} {}",
                if healthy { "healthy" } else { "unavailable" }
            ),
            (Some(healthy), _, _) => {
                if healthy {
                    "healthy".to_owned()
                } else {
                    "unavailable".to_owned()
                }
            }
            _ => "unreported".to_owned(),
        }
    }

    fn format_global_snapshot_freshness(status: Option<&MeshStatus>) -> String {
        let Some(status) = status else {
            return "unavailable".to_owned();
        };
        let collector = &status.orchestration.collector;
        match (
            collector.nodes_current,
            collector.nodes_stale,
            collector.nodes_awaiting,
        ) {
            (Some(current), Some(stale), Some(awaiting)) => {
                format!("{current} current · {stale} stale · {awaiting} awaiting")
            }
            _ => "fleet freshness unavailable".to_owned(),
        }
    }

    fn optional_u64(value: Option<u64>) -> String {
        value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "pending".to_owned())
    }

    fn format_publication_value(value: Option<u64>) -> String {
        value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "not reported".to_owned())
    }

    fn format_publication_duration(value: Option<u64>) -> String {
        value
            .map(format_duration_us)
            .unwrap_or_else(|| "not measured".to_owned())
    }

    fn format_optional_duration(value: Option<u64>) -> String {
        value
            .map(format_duration_us)
            .unwrap_or_else(|| "pending".to_owned())
    }

    fn format_optional_ppm(value: Option<u64>) -> String {
        value
            .map(|value| format!("{:.3}%", value as f64 / 10_000.0))
            .unwrap_or_else(|| "pending".to_owned())
    }

    fn format_duration_us(value: u64) -> String {
        if value >= 1_000_000 {
            format!("{:.2} s", value as f64 / 1_000_000.0)
        } else if value >= 1_000 {
            format!("{:.2} ms", value as f64 / 1_000.0)
        } else {
            format!("{value} µs")
        }
    }

    fn format_age_ms(value: u64) -> String {
        if value >= 1_000 {
            format!("{:.2} s", value as f64 / 1_000.0)
        } else {
            format!("{value} ms")
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ObserverFilter {
        Thumbs,
        UpTo720,
        All,
    }

    impl ObserverFilter {
        fn matches(self, feed: &ObserverFeedDescriptor) -> bool {
            match self {
                Self::Thumbs => {
                    (feed.role != "source" && feed.height > 0 && feed.height <= 576)
                        || feed.height == 0
                }
                Self::UpTo720 => {
                    (feed.role != "source" && feed.height > 0 && feed.height <= 720)
                        || feed.height == 0
                }
                Self::All => true,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ObserverMode {
        Grid,
        Abr,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PlayerEngine {
        HlsJs,
        Native,
    }

    impl PlayerEngine {
        fn as_str(self) -> &'static str {
            match self {
                Self::HlsJs => "hlsjs",
                Self::Native => "native",
            }
        }
    }

    #[derive(serde::Serialize)]
    struct JsGridSpec {
        id: String,
        #[serde(rename = "videoId")]
        video_id: String,
        url: String,
    }

    #[derive(serde::Deserialize)]
    struct SwitchIngestResponse {
        #[serde(default)]
        ok: bool,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        error: Option<String>,
    }

    fn observer_stream_url(info: &ObserverInfo, slot: usize, path: &str) -> String {
        if let (Some(base), Some(count)) = (info.stream_port_base, info.stream_port_count) {
            if count > 0 {
                let host = web_sys::window()
                    .and_then(|w| w.location().hostname().ok())
                    .filter(|h| !h.is_empty())
                    .unwrap_or_else(|| "127.0.0.1".to_owned());
                let port = base.saturating_add((slot % usize::from(count)) as u16);
                return format!("http://{host}:{port}{path}");
            }
        }
        path.to_owned()
    }

    fn format_mbps(bps: u64) -> String {
        if bps == 0 {
            "—".to_owned()
        } else if bps >= 10_000_000 {
            format!("{:.1}M", bps as f64 / 1_000_000.0)
        } else {
            format!("{:.2}M", bps as f64 / 1_000_000.0)
        }
    }

    fn latency_tone(ms: Option<u64>) -> &'static str {
        match ms {
            Some(v) if v < 1_200 => "healthy",
            Some(v) if v < 2_500 => "warn",
            Some(_) => "error",
            None => "muted",
        }
    }

    #[component]
    fn ObserverPage(
        contrib: ReadSignal<Option<ContribStatus>>,
        edge: ReadSignal<Option<MeshStatus>>,
        on_refresh: Callback<()>,
    ) -> impl IntoView {
        let _ = edge;
        let (mode, set_mode) = signal(ObserverMode::Grid);
        let (filter, set_filter) = signal(ObserverFilter::Thumbs);
        let (engine, set_engine) = signal(PlayerEngine::HlsJs);
        let (paused, set_paused) = signal(false);
        let (focused_id, set_focused_id) = signal(None::<String>);
        let (observer_info, set_observer_info) = signal(ObserverInfo::default());
        let (info_loaded, set_info_loaded) = signal(false);
        let (switch_banner, set_switch_banner) = signal(None::<String>);
        let (switching, set_switching) = signal(false);
        let (metrics, set_metrics) = signal(ObserverPlayerSnapshot::default());
        let (master_m3u8, set_master_m3u8) = signal(String::from("Loading /live/1/master.m3u8…"));

        // Fetch optional local/lab observer metadata (SRT/RIST switcher + port pool).
        spawn_local(async move {
            if let Ok(resp) = Request::get("/api/observer-info").send().await {
                if resp.ok() {
                    if let Ok(info) = resp.json::<ObserverInfo>().await {
                        set_observer_info.set(info);
                    }
                }
            }
            set_info_loaded.set(true);
        });

        let all_feeds = Memo::new(move |_| build_observer_feeds(contrib.get().as_ref()));
        let visible_feeds = Memo::new(move |_| {
            let feeds = all_feeds.get();
            let flt = filter.get();
            let filtered: Vec<_> = feeds.iter().filter(|f| flt.matches(f)).cloned().collect();
            if filtered.is_empty() {
                feeds
            } else {
                filtered
            }
        });

        let fetch_master_m3u8 = move || {
            let source_id = all_feeds
                .get_untracked()
                .first()
                .map(|f| f.id.clone())
                .unwrap_or_else(|| "1".to_owned());
            let path = format!("/live/{source_id}/master.m3u8");
            spawn_local(async move {
                match Request::get(&path).send().await {
                    Ok(resp) if resp.ok() => {
                        if let Ok(text) = resp.text().await {
                            set_master_m3u8.set(text);
                        }
                    }
                    Ok(resp) => set_master_m3u8.set(format!("HTTP {}", resp.status())),
                    Err(err) => set_master_m3u8.set(format!("Error: {err}")),
                }
            });
        };

        // Sync JS players whenever visible feeds, mode, engine, or port pool changes.
        Effect::new(move |_| {
            if !info_loaded.get() {
                return;
            }
            let info = observer_info.get();
            let cur_mode = mode.get();
            let cur_engine = engine.get().as_str();
            let feeds = all_feeds.get();
            let visible = visible_feeds.get();

            match cur_mode {
                ObserverMode::Grid => {
                    let _ = js_observer_sync_abr("nt-observer-abr-video", "", cur_engine);
                    let specs: Vec<JsGridSpec> = visible
                        .iter()
                        .enumerate()
                        .map(|(idx, f)| {
                            let slot = feeds.iter().position(|x| x.id == f.id).unwrap_or(idx);
                            let path = format!("/live/{}/stream.m3u8", f.id);
                            JsGridSpec {
                                id: f.id.clone(),
                                video_id: format!("nt-obs-vid-{}", f.id),
                                url: observer_stream_url(&info, slot, &path),
                            }
                        })
                        .collect();
                    if let Ok(json) = serde_json::to_string(&specs) {
                        let eng = cur_engine.to_owned();
                        Timeout::new(50, move || {
                            let _ = js_observer_sync_grid(&json, &eng);
                        })
                        .forget();
                    }
                }
                ObserverMode::Abr => {
                    let _ = js_observer_sync_grid("[]", cur_engine);
                    let source_id = feeds
                        .first()
                        .map(|f| f.id.clone())
                        .unwrap_or_else(|| "1".to_owned());
                    let path = format!("/live/{source_id}/master.m3u8");
                    let url = observer_stream_url(&info, 11, &path);
                    let eng = cur_engine.to_owned();
                    Timeout::new(50, move || {
                        let _ = js_observer_sync_abr("nt-observer-abr-video", &url, &eng);
                    })
                    .forget();
                    fetch_master_m3u8();
                }
            }
        });

        // Poll player latency/buffer/resolution metrics every 500ms.
        let poll_interval = StoredValue::new_local(Interval::new(500, move || {
            if let Ok(json) = js_observer_poll_metrics() {
                if let Ok(snap) = serde_json::from_str::<ObserverPlayerSnapshot>(&json) {
                    set_metrics.set(snap);
                }
            }
        }));
        on_cleanup(move || {
            poll_interval.dispose();
            let _ = js_observer_destroy_all();
        });

        let switch_ingest = move |proto: &'static str| {
            if switching.get_untracked() {
                return;
            }
            set_switching.set(true);
            set_switch_banner.set(Some(format!(
                "Switching live 4K sender to {}…",
                proto.to_uppercase()
            )));
            let refresh_cb = on_refresh;
            spawn_local(async move {
                let url = format!("/api/switch-ingest?mode={proto}");
                match Request::post(&url).send().await {
                    Ok(resp) => match resp.json::<SwitchIngestResponse>().await {
                        Ok(body) if body.ok => {
                            let target = body.target.unwrap_or_default();
                            set_observer_info.update(|info| {
                                info.active_ingest = Some(body.mode.unwrap_or_else(|| proto.to_owned()));
                            });
                            set_switch_banner.set(Some(format!(
                                "Live sender switched to {} ({target})",
                                proto.to_uppercase()
                            )));
                            refresh_cb.run(());
                            Timeout::new(2_500, move || {
                                let _ = js_observer_resync(None);
                                refresh_cb.run(());
                            })
                            .forget();
                        }
                        Ok(body) => {
                            set_switch_banner.set(Some(format!(
                                "Switch failed: {}",
                                body.error.unwrap_or_else(|| "unknown error".to_owned())
                            )));
                        }
                        Err(err) => {
                            set_switch_banner.set(Some(format!("Switch response error: {err}")));
                        }
                    },
                    Err(err) => {
                        set_switch_banner.set(Some(format!("Switch request failed: {err}")));
                    }
                }
                set_switching.set(false);
            });
        };

        let metrics_for = move |id: &str| -> Option<ObserverFeedMetrics> {
            metrics.get().feeds.into_iter().find(|m| m.id == id)
        };

        let latency_summary = move || {
            let mut lats: Vec<u64> = metrics
                .get()
                .feeds
                .into_iter()
                .filter(|m| m.playing)
                .filter_map(|m| m.latency_ms)
                .collect();
            if lats.is_empty() {
                return "—".to_owned();
            }
            lats.sort_unstable();
            let min = lats[0];
            let med = lats[lats.len() / 2];
            let max = lats[lats.len() - 1];
            format!("{min} / {med} / {max} ms")
        };

        view! {
            <section class="observer-shell">
                <div class="observer-toolbar">
                    <div class="observer-controls">
                        <div class="obs-seg" role="tablist">
                            <button
                                class=move || if mode.get() == ObserverMode::Grid { "active" } else { "" }
                                on:click=move |_| set_mode.set(ObserverMode::Grid)
                            >"Live Grid"</button>
                            <button
                                class=move || if mode.get() == ObserverMode::Abr { "active" } else { "" }
                                on:click=move |_| set_mode.set(ObserverMode::Abr)
                            >"ABR Master"</button>
                        </div>

                        <Show when=move || mode.get() == ObserverMode::Grid>
                            <div class="obs-seg" title="Choose which versions to decode in the browser">
                                <button
                                    class=move || if filter.get() == ObserverFilter::Thumbs { "active" } else { "" }
                                    on:click=move |_| set_filter.set(ObserverFilter::Thumbs)
                                >"Thumbs ≤576p"</button>
                                <button
                                    class=move || if filter.get() == ObserverFilter::UpTo720 { "active" } else { "" }
                                    on:click=move |_| set_filter.set(ObserverFilter::UpTo720)
                                >"≤720p"</button>
                                <button
                                    class=move || if filter.get() == ObserverFilter::All { "active" } else { "" }
                                    on:click=move |_| set_filter.set(ObserverFilter::All)
                                >"All (incl 4K/HD)"</button>
                            </div>
                        </Show>

                        <div class="obs-seg" title="Playback engine">
                            <button
                                class=move || if engine.get() == PlayerEngine::HlsJs { "active" } else { "" }
                                on:click=move |_| set_engine.set(PlayerEngine::HlsJs)
                            >"hls.js"</button>
                            <button
                                class=move || if engine.get() == PlayerEngine::Native { "active" } else { "" }
                                on:click=move |_| set_engine.set(PlayerEngine::Native)
                            >"Native HLS"</button>
                        </div>

                        <Show when=move || observer_info.get().can_switch_ingest>
                            <div class="obs-seg obs-seg-proto" title="Switch live 4K test sender between SRT and RIST">
                                <button
                                    class=move || if observer_info.get().active_ingest.as_deref() == Some("srt") { "active" } else { "" }
                                    disabled=move || switching.get()
                                    on:click=move |_| switch_ingest("srt")
                                >"Ingest: SRT"</button>
                                <button
                                    class=move || if observer_info.get().active_ingest.as_deref() == Some("rist") { "active" } else { "" }
                                    disabled=move || switching.get()
                                    on:click=move |_| switch_ingest("rist")
                                >"Ingest: RIST"</button>
                            </div>
                        </Show>
                    </div>

                    <div class="observer-controls">
                        <button class="action-button" on:click=move |_| { let _ = js_observer_resync(None); }>
                            "Resync Live"
                        </button>
                        <button
                            class=move || if paused.get() { "action-button paused" } else { "action-button" }
                            on:click=move |_| {
                                let next = !paused.get_untracked();
                                set_paused.set(next);
                                let _ = js_observer_set_paused(next);
                            }
                        >
                            {move || if paused.get() { "Play All" } else { "Pause All" }}
                        </button>
                    </div>
                </div>

                {move || switch_banner.get().map(|msg| view! {
                    <div class="observer-banner">{msg}</div>
                })}

                <div class="summary-grid observer-summary">
                    <SummaryCard
                        label="Hardware backend"
                        value=move || {
                            contrib.get()
                                .and_then(|c| c.transcoder)
                                .map(|tc| tc.backend)
                                .unwrap_or_else(|| "passthrough".to_owned())
                        }
                        detail=move || {
                            contrib.get()
                                .and_then(|c| c.transcoder)
                                .map(|tc| format!("state={} · auto_probe={}", tc.state, tc.auto_probe_source))
                                .unwrap_or_else(|| "awaiting transcoder status".to_owned())
                        }
                    />
                    <SummaryCard
                        label="Active ingest"
                        value=move || {
                            let active: Vec<String> = contrib.get()
                                .map(|c| {
                                    c.runtime.ingest_sessions.recent.into_iter()
                                        .filter(|s| s.state == "active")
                                        .map(|s| s.protocol.to_uppercase())
                                        .collect()
                                })
                                .unwrap_or_default();
                            if !active.is_empty() {
                                active.join(", ")
                            } else {
                                observer_info.get().active_ingest
                                    .map(|p| p.to_uppercase())
                                    .unwrap_or_else(|| "idle".to_owned())
                            }
                        }
                        detail=move || {
                            contrib.get()
                                .map(|c| format!(
                                    "{} CC errors · {} drops",
                                    c.runtime.mpeg_ts.continuity_errors,
                                    c.runtime.mpeg_ts.payload_drops
                                ))
                                .unwrap_or_else(|| "telemetry opening".to_owned())
                        }
                    />
                    <SummaryCard
                        label="Live source"
                        value=move || {
                            contrib.get()
                                .and_then(|c| c.transcoder)
                                .map(|tc| format!(
                                    "{}×{} {}",
                                    tc.source_width,
                                    tc.source_height,
                                    tc.source_codec.unwrap_or_default().to_uppercase()
                                ))
                                .unwrap_or_else(|| "—".to_owned())
                        }
                        detail=move || {
                            contrib.get()
                                .and_then(|c| c.transcoder)
                                .map(|tc| format!(
                                    "decoded {} · {:.2} fps",
                                    tc.decoded_frames,
                                    tc.frame_rate_millihertz as f64 / 1_000.0
                                ))
                                .unwrap_or_else(|| "waiting for video".to_owned())
                        }
                    />
                    <SummaryCard
                        label="Transcoded outputs"
                        value=move || {
                            contrib.get()
                                .and_then(|c| c.transcoder)
                                .map(|tc| {
                                    let active = tc.renditions.iter().filter(|r| r.active).count();
                                    format!("{active} / {} active", tc.renditions.len())
                                })
                                .unwrap_or_else(|| "—".to_owned())
                        }
                        detail=move || {
                            contrib.get()
                                .and_then(|c| c.transcoder)
                                .map(|tc| format!(
                                    "encoded {} · audio_drop {}",
                                    tc.encoded_frames,
                                    tc.dropped_audio_frames
                                ))
                                .unwrap_or_else(|| "no ladder reported".to_owned())
                        }
                    />
                    <SummaryCard
                        label="Live latency (min/med/max)"
                        value=latency_summary
                        detail=move || {
                            contrib.get()
                                .and_then(|c| c.transcoder)
                                .map(|tc| {
                                    match tc.last_error {
                                        Some(err) => format!("errors={} ({err})", tc.errors),
                                        None => format!("errors={} · sessions={}", tc.errors, tc.sessions_started),
                                    }
                                })
                                .unwrap_or_else(|| "0 errors".to_owned())
                        }
                    />
                </div>

                <Show when=move || mode.get() == ObserverMode::Grid>
                    <div class="observer-grid">
                        <For
                            each=move || visible_feeds.get()
                            key=|f| format!("{}:{}", f.id, f.height)
                            let(feed)
                        >
                            {
                                let feed_id = feed.id.clone();
                                let id_focus = feed_id.clone();
                                let id_focus_cls = feed_id.clone();
                                let id_mute = feed_id.clone();
                                let id_mute_lbl = feed_id.clone();
                                let id_live = feed_id.clone();
                                let id_badge = feed_id.clone();
                                let id_res = feed_id.clone();
                                let id_lat = feed_id.clone();
                                let id_buf = feed_id.clone();
                                let id_err = feed_id.clone();
                                let id_frm = feed_id.clone();
                                let is_source = feed.role == "source";
                                let target_tag = format!(
                                    "stream {} · {}×{} · {}",
                                    feed.id,
                                    feed.width,
                                    feed.height,
                                    format_mbps(feed.avg_bps)
                                );
                                let video_el_id = format!("nt-obs-vid-{}", feed.id);

                                view! {
                                    <article class=move || {
                                        let mut cls = String::from("observer-card");
                                        if is_source { cls.push_str(" is-source"); }
                                        if focused_id.get().as_deref() == Some(id_focus_cls.as_str()) {
                                            cls.push_str(" is-focused");
                                        }
                                        cls
                                    }>
                                        <div class="observer-card-head">
                                            <div class="observer-card-title">
                                                <strong>{feed.label.clone()}</strong>
                                            </div>
                                            <span class="observer-card-tag">{target_tag}</span>
                                        </div>
                                        <div class="observer-video-wrap">
                                            <video id=video_el_id muted autoplay playsinline></video>
                                            <div class=move || {
                                                let m = metrics_for(&id_badge);
                                                let tone = match m {
                                                    Some(ref s) if s.playing => latency_tone(s.latency_ms),
                                                    _ => "warn",
                                                };
                                                format!("observer-badge {tone}")
                                            }>
                                                {move || match metrics_for(&feed_id) {
                                                    Some(s) if s.playing => format!(
                                                        "{}×{} · {}",
                                                        s.width,
                                                        s.height,
                                                        s.latency_ms.map(|v| format!("{v} ms")).unwrap_or_else(|| "—".to_owned())
                                                    ),
                                                    Some(s) => s.status,
                                                    None => "connecting…".to_owned(),
                                                }}
                                            </div>
                                        </div>
                                        <div class="observer-metrics">
                                            <div>
                                                <span>"DECODED"</span>
                                                <strong>{move || match metrics_for(&id_res) {
                                                    Some(s) if s.width > 0 => format!("{}×{}", s.width, s.height),
                                                    _ => "waiting…".to_owned(),
                                                }}</strong>
                                            </div>
                                            <div>
                                                <span>"LATENCY"</span>
                                                <strong>{move || metrics_for(&id_lat).and_then(|s| s.latency_ms).map(|v| format!("{v} ms")).unwrap_or_else(|| "—".to_owned())}</strong>
                                            </div>
                                            <div>
                                                <span>"BUFFER"</span>
                                                <strong>{move || metrics_for(&id_buf).and_then(|s| s.buffer_ms).map(|v| format!("{v} ms")).unwrap_or_else(|| "—".to_owned())}</strong>
                                            </div>
                                            <div>
                                                <span>"FRAMES"</span>
                                                <strong>{move || {
                                                    all_feeds.get()
                                                        .into_iter()
                                                        .find(|x| x.id == id_frm)
                                                        .map(|x| x.frames.to_string())
                                                        .unwrap_or_else(|| "—".to_owned())
                                                }}</strong>
                                            </div>
                                        </div>
                                        <div class="observer-card-foot">
                                            <span class="observer-path">
                                                {move || match metrics_for(&id_err).and_then(|s| s.error) {
                                                    Some(err) => format!("err: {err}"),
                                                    None => format!("/live/{}/stream.m3u8", feed.id),
                                                }}
                                            </span>
                                            <div class="observer-mini-actions">
                                                <button on:click=move |_| {
                                                    let cur = focused_id.get_untracked();
                                                    if cur.as_deref() == Some(id_focus.as_str()) {
                                                        set_focused_id.set(None);
                                                    } else {
                                                        set_focused_id.set(Some(id_focus.clone()));
                                                    }
                                                }>"Focus"</button>
                                                <button on:click=move |_| { let _ = js_observer_toggle_mute(&id_mute); }>
                                                    {move || if metrics_for(&id_mute_lbl).map(|s| s.muted).unwrap_or(true) { "Unmute" } else { "Mute" }}
                                                </button>
                                                <button on:click=move |_| { let _ = js_observer_resync(Some(&id_live)); }>"Live"</button>
                                            </div>
                                        </div>
                                    </article>
                                }
                            }
                        </For>
                    </div>
                </Show>

                <Show when=move || mode.get() == ObserverMode::Abr>
                    <div class="observer-abr-grid">
                        <section class="data-panel">
                            <PanelTitle title="Adaptive Master Playlist" detail="Live ABR playback of /live/1/master.m3u8" />
                            <div class="observer-video-wrap observer-abr-video">
                                <video id="nt-observer-abr-video" muted autoplay playsinline controls></video>
                            </div>
                            <div class="observer-metrics">
                                <div>
                                    <span>"LEVEL"</span>
                                    <strong>{move || metrics.get().abr.map(|a| a.level_label).unwrap_or_else(|| "auto".to_owned())}</strong>
                                </div>
                                <div>
                                    <span>"DECODED"</span>
                                    <strong>{move || metrics.get().abr.filter(|a| a.width > 0).map(|a| format!("{}×{}", a.width, a.height)).unwrap_or_else(|| "—".to_owned())}</strong>
                                </div>
                                <div>
                                    <span>"LATENCY"</span>
                                    <strong>{move || metrics.get().abr.and_then(|a| a.latency_ms).map(|v| format!("{v} ms")).unwrap_or_else(|| "—".to_owned())}</strong>
                                </div>
                                <div>
                                    <span>"BUFFER"</span>
                                    <strong>{move || metrics.get().abr.and_then(|a| a.buffer_ms).map(|v| format!("{v} ms")).unwrap_or_else(|| "—".to_owned())}</strong>
                                </div>
                            </div>
                            <div class="observer-level-pills">
                                <button
                                    class=move || if metrics.get().abr.map(|a| a.current_level).unwrap_or(-1) < 0 { "action-button" } else { "action-button paused" }
                                    on:click=move |_| { let _ = js_observer_set_abr_level(-1); }
                                >"Auto ABR"</button>
                                <For
                                    each=move || metrics.get().abr.map(|a| a.levels).unwrap_or_default()
                                    key=|lvl| lvl.index
                                    let(lvl)
                                >
                                    <button
                                        class="action-button"
                                        on:click=move |_| { let _ = js_observer_set_abr_level(lvl.index); }
                                    >{format!("{}p · {}", lvl.height, format_mbps(lvl.bitrate))}</button>
                                </For>
                            </div>
                        </section>

                        <section class="data-panel">
                            <div class="observer-m3u8-head">
                                <PanelTitle title="Live master.m3u8" detail="Multivariant playlist served by edge" />
                                <button class="action-button" on:click=move |_| fetch_master_m3u8()>"Refresh"</button>
                            </div>
                            <pre class="observer-m3u8-pre">{move || master_m3u8.get()}</pre>
                        </section>
                    </div>
                </Show>

                <section class="data-panel table-panel">
                    <PanelTitle
                        title="All versions & live latency"
                        detail="Hardware transcoder ladder joined with live browser decoder telemetry"
                    />
                    <div class="table-shell">
                        <table>
                            <thead>
                                <tr>
                                    <th>"Stream"</th>
                                    <th>"Role"</th>
                                    <th>"Target"</th>
                                    <th>"Decoded"</th>
                                    <th>"Bitrate"</th>
                                    <th>"Latency"</th>
                                    <th>"Buffer"</th>
                                    <th>"Frames"</th>
                                    <th>"Dropped"</th>
                                    <th>"State"</th>
                                </tr>
                            </thead>
                            <tbody>
                                <For
                                    each=move || all_feeds.get()
                                    key=|f| f.id.clone()
                                    let(feed)
                                >
                                    {
                                        let id_dec = feed.id.clone();
                                        let id_lat = feed.id.clone();
                                        let id_buf = feed.id.clone();
                                        let id_drp = feed.id.clone();
                                        let id_st = feed.id.clone();
                                        let id_frm = feed.id.clone();
                                        let active_flag = feed.active;
                                        view! {
                                            <tr>
                                                <td class="strong-cell">{feed.id.clone()}</td>
                                                <td>{feed.role.clone()}</td>
                                                <td class="mono-cell">{format!("{}×{}", feed.width, feed.height)}</td>
                                                <td class="mono-cell">{move || match metrics_for(&id_dec) {
                                                    Some(s) if s.width > 0 => format!("{}×{}", s.width, s.height),
                                                    Some(_) => "waiting…".to_owned(),
                                                    None => "filtered (UI)".to_owned(),
                                                }}</td>
                                                <td class="mono-cell">{format!("{} / {}", format_mbps(feed.avg_bps), format_mbps(feed.peak_bps))}</td>
                                                <td class="mono-cell">{move || metrics_for(&id_lat).and_then(|s| s.latency_ms).map(|v| format!("{v} ms")).unwrap_or_else(|| "—".to_owned())}</td>
                                                <td class="mono-cell">{move || metrics_for(&id_buf).and_then(|s| s.buffer_ms).map(|v| format!("{v} ms")).unwrap_or_else(|| "—".to_owned())}</td>
                                                <td class="mono-cell">{move || {
                                                    all_feeds.get()
                                                        .into_iter()
                                                        .find(|x| x.id == id_frm)
                                                        .map(|x| x.frames.to_string())
                                                        .unwrap_or_else(|| "—".to_owned())
                                                }}</td>
                                                <td class="mono-cell">{move || metrics_for(&id_drp).map(|s| s.dropped_frames.to_string()).unwrap_or_else(|| "—".to_owned())}</td>
                                                <td>{move || match metrics_for(&id_st) {
                                                    Some(s) if s.playing => view! { <StatePill state="live".to_owned() /> }.into_any(),
                                                    Some(s) => view! { <StatePill state=s.status /> }.into_any(),
                                                    None => view! { <StatePill state=if active_flag { "active".to_owned() } else { "idle".to_owned() } /> }.into_any(),
                                                }}</td>
                                            </tr>
                                        }
                                    }
                                </For>
                            </tbody>
                        </table>
                    </div>
                </section>
            </section>
        }
    }

    fn format_age(value: u64) -> String {
        if value >= 60_000 {
            format!("{:.1} min ago", value as f64 / 60_000.0)
        } else if value >= 1_000 {
            format!("{:.1} s ago", value as f64 / 1_000.0)
        } else {
            format!("{value} ms ago")
        }
    }

    fn format_event_time(unix_ms: u64) -> String {
        if unix_ms == 0 {
            "time pending".to_owned()
        } else {
            format_age(now_unix_ms().saturating_sub(unix_ms))
        }
    }

    fn format_bytes(value: u64) -> String {
        const KIB: f64 = 1_024.0;
        const MIB: f64 = KIB * KIB;
        const GIB: f64 = MIB * KIB;
        let value = value as f64;
        if value >= GIB {
            format!("{:.2} GiB", value / GIB)
        } else if value >= MIB {
            format!("{:.2} MiB", value / MIB)
        } else if value >= KIB {
            format!("{:.1} KiB", value / KIB)
        } else {
            format!("{} B", value as u64)
        }
    }

    fn format_bps(value: u64) -> String {
        if value >= 1_000_000_000 {
            format!("{:.2} Gbps", value as f64 / 1_000_000_000.0)
        } else if value >= 1_000_000 {
            format!("{:.2} Mbps", value as f64 / 1_000_000.0)
        } else if value >= 1_000 {
            format!("{:.2} Kbps", value as f64 / 1_000.0)
        } else if value == 0 {
            "capacity pending".to_owned()
        } else {
            format!("{value} bps")
        }
    }

    fn humanize_code(code: &str) -> String {
        nonempty_owned(
            code.trim_start_matches("mesh_").replace('_', " "),
            "service event",
        )
    }

    fn nonempty_owned(value: String, fallback: &str) -> String {
        if value.is_empty() {
            fallback.to_owned()
        } else {
            value
        }
    }

    fn now_unix_ms() -> u64 {
        js_sys::Date::now().max(0.0) as u64
    }

    fn snapshot_age_ms(snapshot_unix_ms: u64) -> Option<u64> {
        let now = now_unix_ms();
        (snapshot_unix_ms > 0 && snapshot_unix_ms <= now.saturating_add(SNAPSHOT_CLOCK_SKEW_MS))
            .then_some(now.saturating_sub(snapshot_unix_ms))
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    app::run();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    println!("Needletail Operations builds for wasm32-unknown-unknown");
}
