//! Hosted Wavey Cloud control views inside Needletail Operations (Leptos CSR).
//!
//! Talks to `/v1/*` (same-origin via the orchestration Linode's Caddy reverse
//! proxy to `api.wavey.io`, or an operator-supplied base URL) for:
//!   - Provisioning & Clouds (`#deploy`): create, deploy (indefinite hosted or
//!     bounded BYO), scale edges, tear down, inspect agents.
//!   - API Keys & Access (`#keys`): list, mint (one-time secret), revoke.
//!   - Account & Billing (`#account`): Wavey ID (Zeroth) magic-link + 6-digit
//!     code login, email/password fallback, org/plan status, Stripe Checkout
//!     and Billing Portal redirects.

use gloo_net::http::Request;
use gloo_timers::callback::Interval;
use web_sys::RequestCredentials;
use leptos::prelude::*;
use needletail_mission_control::cloud::{
    api_url, cloud_contributor_origins, cloud_ui_url_for_slug, customer_tab_from_location,
    default_region_capacity, ops_redirect_for_customer_path, parse_api_error, preset_topology,
    project_region_percent, recommended_caps, region_coordinates, region_hourly_usd,
    sanitize_cloud_name, topology_hourly_usd, topology_node_count, topology_set_origin,
    topology_toggle_region, ApiKeyCreateRequest, ApiKeyCreateResponse, ApiKeyItem, AppSurface,
    BillingCheckoutRequest, BillingCheckoutResponse, BillingPortalRequest, BillingPortalResponse,
    BillingStatusResponse, CliTokenCreateRequest, CliTokenCreateResponse, CliTokenItem, CloudAgent,
    CloudCapacityPutRequest, CloudCreateRequest,
    CloudDeployRequest, CloudItem, CloudJobItem, CloudNodesStatsResponse, CloudPresetId,
    CloudProject, CloudRegionPowerRequest, CloudScaleRequest, CloudTeardownRequest, CloudTopology,
    CloudUpdateRequest, CustomerTab, LinodeConnection, LinodeConnectionCreateRequest, ListEnvelope,
    LoginRequest, MagicLinkConsumeBody, MagicLinkConsumeResponse, MagicLinkPollBody,
    MagicLinkPollResponse, MagicLinkRequestBody, MagicLinkRequestResponse, ManagedAgent, MeResponse,
    ProjectCreateRequest, SignupRequest, CONTRIBUTOR_PLANS,
    DEDICATED_PLANS, DEFAULT_API_URL, DEFAULT_CLOUD_UI_URL, DEFAULT_OPS_URL, DEFAULT_STATUS_URL,
    REGION_GROUPS, SUPPORTED_REGIONS,
};
use serde::{de::DeserializeOwned, Serialize};
use wasm_bindgen::{closure::Closure, prelude::wasm_bindgen, JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = needletailSealLinodeToken, catch)]
    fn js_seal_linode_token(
        public_key: &str,
        org_id: &str,
        token: &str,
    ) -> Result<js_sys::Promise, JsValue>;
}

async fn seal_linode_token_browser(
    public_key: &str,
    org_id: &str,
    token: &str,
) -> Result<String, String> {
    let promise = js_seal_linode_token(public_key, org_id, token).map_err(|e| {
        e.as_string()
            .unwrap_or_else(|| "Browser WebCrypto sealer unavailable (reload page).".to_owned())
    })?;
    let val = JsFuture::from(promise).await.map_err(|e| {
        js_sys::Reflect::get(&e, &JsValue::from_str("message"))
            .ok()
            .and_then(|m| m.as_string())
            .or_else(|| e.as_string())
            .unwrap_or_else(|| "Failed to seal Linode token in browser.".to_owned())
    })?;
    val.as_string()
        .ok_or_else(|| "Unexpected non-string sealed token output.".to_owned())
}

#[derive(Clone, Copy)]
pub struct CloudSession {
    pub surface: AppSurface,
    pub api_base: ReadSignal<String>,
    pub set_api_base: WriteSignal<String>,
    pub cloud_ui_base: ReadSignal<String>,
    pub set_cloud_ui_base: WriteSignal<String>,
    pub ops_ui_base: ReadSignal<String>,
    pub me: ReadSignal<Option<MeResponse>>,
    pub set_me: WriteSignal<Option<MeResponse>>,
    pub projects: ReadSignal<Vec<CloudProject>>,
    pub set_projects: WriteSignal<Vec<CloudProject>>,
    pub selected_project: ReadSignal<String>,
    pub set_selected_project: WriteSignal<String>,
    pub selected_cloud: ReadSignal<String>,
    pub set_selected_cloud: WriteSignal<String>,
    pub agents: ReadSignal<Vec<CloudAgent>>,
    pub set_agents: WriteSignal<Vec<CloudAgent>>,
    pub managed_agents: ReadSignal<Vec<ManagedAgent>>,
    pub set_managed_agents: WriteSignal<Vec<ManagedAgent>>,
    pub linode_connections: ReadSignal<Vec<LinodeConnection>>,
    pub set_linode_connections: WriteSignal<Vec<LinodeConnection>>,
    pub clouds: ReadSignal<Vec<CloudItem>>,
    pub set_clouds: WriteSignal<Vec<CloudItem>>,
    pub jobs: ReadSignal<Vec<CloudJobItem>>,
    pub set_jobs: WriteSignal<Vec<CloudJobItem>>,
    pub node_stats: ReadSignal<Option<CloudNodesStatsResponse>>,
    pub set_node_stats: WriteSignal<Option<CloudNodesStatsResponse>>,
    pub node_stats_error: ReadSignal<Option<String>>,
    pub set_node_stats_error: WriteSignal<Option<String>>,
    pub keys: ReadSignal<Vec<ApiKeyItem>>,
    pub set_keys: WriteSignal<Vec<ApiKeyItem>>,
    pub billing: ReadSignal<Option<BillingStatusResponse>>,
    pub set_billing: WriteSignal<Option<BillingStatusResponse>>,
    pub status_error: ReadSignal<Option<String>>,
    pub set_status_error: WriteSignal<Option<String>>,
    pub busy: ReadSignal<bool>,
    pub set_busy: WriteSignal<bool>,
    pub initialized: ReadSignal<bool>,
    pub set_initialized: WriteSignal<bool>,
}

fn query_param(name: &str) -> Option<String> {
    let search = web_sys::window().and_then(|w| w.location().search().ok())?;
    let prefix = format!("{name}=");
    for pair in search.trim_start_matches('?').split('&') {
        if let Some(raw) = pair.strip_prefix(&prefix) {
            let decoded = raw
                .replace("%3A", ":")
                .replace("%2F", "/")
                .replace("%3F", "?")
                .replace("%3D", "=")
                .replace("%26", "&");
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

fn initial_api_base(surface: AppSurface) -> String {
    if let Some(raw) = query_param("api") {
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return raw.trim_end_matches('/').to_owned();
        }
    }
    let host = web_sys::window()
        .and_then(|w| w.location().hostname().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if surface == AppSurface::CustomerApp && host.starts_with("app.") {
        return "https://api.wavey.io".to_owned();
    }
    // Same-origin `/v1/*` on wavey.io (and behind Caddy / local dev proxies).
    let _ = DEFAULT_API_URL;
    String::new()
}

fn initial_cloud_ui_base() -> String {
    if let Some(decoded) = query_param("cloud_ui") {
        if decoded.starts_with("http://") || decoded.starts_with("https://") {
            return decoded.trim_end_matches('/').to_owned();
        }
    }
    DEFAULT_CLOUD_UI_URL.to_owned()
}

fn initial_ops_ui_base() -> String {
    if let Some(decoded) = query_param("ops_url") {
        if decoded.starts_with("http://") || decoded.starts_with("https://") {
            return decoded.trim_end_matches('/').to_owned();
        }
    }
    DEFAULT_OPS_URL.to_owned()
}

pub fn create_cloud_session(surface: AppSurface) -> CloudSession {
    let (api_base, set_api_base) = signal(initial_api_base(surface));
    let (cloud_ui_base, set_cloud_ui_base) = signal(initial_cloud_ui_base());
    let (ops_ui_base, _set_ops_ui_base) = signal(initial_ops_ui_base());
    let (me, set_me) = signal(None::<MeResponse>);
    let (projects, set_projects) = signal(Vec::<CloudProject>::new());
    let (selected_project, set_selected_project) = signal(String::new());
    let (selected_cloud, set_selected_cloud) = signal(String::new());
    let (agents, set_agents) = signal(Vec::<CloudAgent>::new());
    let (managed_agents, set_managed_agents) = signal(Vec::<ManagedAgent>::new());
    let (linode_connections, set_linode_connections) = signal(Vec::<LinodeConnection>::new());
    let (clouds, set_clouds) = signal(Vec::<CloudItem>::new());
    let (jobs, set_jobs) = signal(Vec::<CloudJobItem>::new());
    let (node_stats, set_node_stats) = signal(None::<CloudNodesStatsResponse>);
    let (node_stats_error, set_node_stats_error) = signal(None::<String>);
    let (keys, set_keys) = signal(Vec::<ApiKeyItem>::new());
    let (billing, set_billing) = signal(None::<BillingStatusResponse>);
    let (status_error, set_status_error) = signal(None::<String>);
    let (busy, set_busy) = signal(false);
    let (initialized, set_initialized) = signal(false);

    CloudSession {
        surface,
        api_base,
        set_api_base,
        cloud_ui_base,
        set_cloud_ui_base,
        ops_ui_base,
        me,
        set_me,
        projects,
        set_projects,
        selected_project,
        set_selected_project,
        selected_cloud,
        set_selected_cloud,
        agents,
        set_agents,
        managed_agents,
        set_managed_agents,
        linode_connections,
        set_linode_connections,
        clouds,
        set_clouds,
        jobs,
        set_jobs,
        node_stats,
        set_node_stats,
        node_stats_error,
        set_node_stats_error,
        keys,
        set_keys,
        billing,
        set_billing,
        status_error,
        set_status_error,
        busy,
        set_busy,
        initialized,
        set_initialized,
    }
}

async fn api_get<T: DeserializeOwned>(base: &str, path: &str) -> Result<T, String> {
    let url = api_url(base, path);
    let resp = Request::get(&url)
        .credentials(RequestCredentials::Include)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("Failed to read response: {e}"))?;
    if !resp.ok() {
        return Err(parse_api_error(status, &text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| format!("Invalid JSON from {path}: {e}"))
}

async fn api_post<B: Serialize, T: DeserializeOwned>(
    base: &str,
    path: &str,
    body: &B,
) -> Result<T, String> {
    let url = api_url(base, path);
    let json_body =
        serde_json::to_string(body).map_err(|e| format!("Serialize error: {e}"))?;
    let resp = Request::post(&url)
        .credentials(RequestCredentials::Include)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .body(json_body)
        .map_err(|e| format!("Request build error: {e}"))?
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("Failed to read response: {e}"))?;
    if !resp.ok() {
        return Err(parse_api_error(status, &text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| format!("Invalid JSON from {path}: {e}"))
}

async fn api_put<B: Serialize, T: DeserializeOwned>(
    base: &str,
    path: &str,
    body: &B,
) -> Result<T, String> {
    let url = api_url(base, path);
    let json_body =
        serde_json::to_string(body).map_err(|e| format!("Serialize error: {e}"))?;
    let resp = Request::put(&url)
        .credentials(RequestCredentials::Include)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .body(json_body)
        .map_err(|e| format!("Request build error: {e}"))?
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("Failed to read response: {e}"))?;
    if !resp.ok() {
        return Err(parse_api_error(status, &text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| format!("Invalid JSON from {path}: {e}"))
}

async fn api_patch<B: Serialize, T: DeserializeOwned>(
    base: &str,
    path: &str,
    body: &B,
) -> Result<T, String> {
    let url = api_url(base, path);
    let json_body =
        serde_json::to_string(body).map_err(|e| format!("Serialize error: {e}"))?;
    let resp = Request::patch(&url)
        .credentials(RequestCredentials::Include)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .body(json_body)
        .map_err(|e| format!("Request build error: {e}"))?
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("Failed to read response: {e}"))?;
    if !resp.ok() {
        return Err(parse_api_error(status, &text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| format!("Invalid JSON from {path}: {e}"))
}

async fn api_post_empty(base: &str, path: &str) -> Result<(), String> {
    let url = api_url(base, path);
    let resp = Request::post(&url)
        .credentials(RequestCredentials::Include)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !resp.ok() {
        return Err(parse_api_error(status, &text));
    }
    Ok(())
}

async fn api_delete(base: &str, path: &str) -> Result<(), String> {
    let url = api_url(base, path);
    let resp = Request::delete(&url)
        .credentials(RequestCredentials::Include)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !resp.ok() {
        return Err(parse_api_error(status, &text));
    }
    Ok(())
}

pub fn refresh_cloud_session(session: CloudSession) {
    spawn_local(async move {
        session.set_busy.set(true);
        let base = session.api_base.get_untracked();
        match api_get::<MeResponse>(&base, "/v1/me").await {
            Ok(me) => {
                session.set_me.set(Some(me));
                session.set_status_error.set(None);

                if let Ok(list) = api_get::<ListEnvelope<CloudProject>>(&base, "/v1/projects").await
                {
                    let current = session.selected_project.get_untracked();
                    let next_proj = if !current.is_empty()
                        && list.items.iter().any(|p| p.id == current)
                    {
                        current
                    } else {
                        list.items
                            .first()
                            .map(|p| p.id.clone())
                            .unwrap_or_default()
                    };
                    session.set_projects.set(list.items);
                    session.set_selected_project.set(next_proj.clone());

                    if !next_proj.is_empty() {
                        load_project_resources(session, next_proj).await;
                    }
                }

                if let Ok(ag) = api_get::<ListEnvelope<CloudAgent>>(&base, "/v1/agents").await {
                    session.set_agents.set(ag.items);
                }
                if let Ok(ma) =
                    api_get::<ListEnvelope<ManagedAgent>>(&base, "/v1/linode/managed-agents").await
                {
                    session.set_managed_agents.set(ma.items);
                }
                if let Ok(lc) =
                    api_get::<ListEnvelope<LinodeConnection>>(&base, "/v1/linode/connections").await
                {
                    session.set_linode_connections.set(lc.items);
                }
                if let Ok(bill) = api_get::<BillingStatusResponse>(&base, "/v1/billing/status").await
                {
                    session.set_billing.set(Some(bill));
                }
            }
            Err(err) => {
                session.set_me.set(None);
                session.set_projects.set(Vec::new());
                session.set_selected_project.set(String::new());
                session.set_selected_cloud.set(String::new());
                session.set_clouds.set(Vec::new());
                session.set_jobs.set(Vec::new());
                session.set_node_stats.set(None);
                session.set_node_stats_error.set(None);
                session.set_keys.set(Vec::new());
                session.set_agents.set(Vec::new());
                session.set_managed_agents.set(Vec::new());
                session.set_linode_connections.set(Vec::new());
                session.set_billing.set(None);
                if !err.starts_with("HTTP 401") {
                    session.set_status_error.set(Some(err));
                } else {
                    session.set_status_error.set(None);
                }
            }
        }
        session.set_initialized.set(true);
        session.set_busy.set(false);
    });
}

async fn load_project_resources(session: CloudSession, project_id: String) {
    let base = session.api_base.get_untracked();
    if let Ok(list) = api_get::<ListEnvelope<CloudItem>>(
        &base,
        &format!("/v1/projects/{project_id}/clouds"),
    )
    .await
    {
        let current_cloud = session.selected_cloud.get_untracked();
        let next_cloud = if !current_cloud.is_empty()
            && list.items.iter().any(|c| c.id == current_cloud)
        {
            current_cloud
        } else {
            list.items
                .iter()
                .find(|c| c.status == "running")
                .or_else(|| list.items.first())
                .map(|c| c.id.clone())
                .unwrap_or_default()
        };
        session.set_clouds.set(list.items);
        session.set_selected_cloud.set(next_cloud.clone());
        if session.surface == AppSurface::Ops && !next_cloud.is_empty() {
            load_cloud_node_stats(session, project_id.clone(), next_cloud).await;
        } else {
            session.set_node_stats.set(None);
            session.set_node_stats_error.set(None);
        }
    }
    if let Ok(list) = api_get::<ListEnvelope<ApiKeyItem>>(
        &base,
        &format!("/v1/projects/{project_id}/keys"),
    )
    .await
    {
        session.set_keys.set(list.items);
    }
    if let Ok(list) = api_get::<ListEnvelope<CloudJobItem>>(
        &base,
        &format!("/v1/projects/{project_id}/jobs?limit=12"),
    )
    .await
    {
        session.set_jobs.set(list.items);
    }
}

pub async fn load_cloud_node_stats(session: CloudSession, project_id: String, cloud_id: String) {
    let base = session.api_base.get_untracked();
    match api_get::<CloudNodesStatsResponse>(
        &base,
        &format!("/v1/projects/{project_id}/clouds/{cloud_id}/nodes/stats"),
    )
    .await
    {
        Ok(resp) => {
            session.set_node_stats.set(Some(resp));
            session.set_node_stats_error.set(None);
        }
        Err(err) => {
            session.set_node_stats.set(None);
            session.set_node_stats_error.set(Some(err));
        }
    }
}

pub fn refresh_cloud_node_stats(session: CloudSession) {
    let proj = session.selected_project.get_untracked();
    let cloud = session.selected_cloud.get_untracked();
    if proj.is_empty() || cloud.is_empty() {
        return;
    }
    spawn_local(async move {
        load_cloud_node_stats(session, proj, cloud).await;
    });
}

fn cloud_status_tone(status: &str) -> &'static str {
    match status {
        "running" => "ok",
        "deploying" | "scaling" | "upgrading" | "tearing_down" => "warn",
        "failed" => "bad",
        _ => "muted",
    }
}

fn job_status_tone(status: &str) -> &'static str {
    match status {
        "succeeded" => "ok",
        "queued" | "claimed" | "running" => "warn",
        "failed" => "bad",
        _ => "muted",
    }
}

fn region_short_city(region_id: &str) -> String {
    region_coordinates(region_id)
        .map(|(_, _, city)| city.to_owned())
        .unwrap_or_else(|| region_id.to_owned())
}

// ── Provision & Clouds Page (#deploy) ────────────────────────────────────────

#[component]
fn DesignerMapPreview(
    topology: ReadSignal<CloudTopology>,
    on_toggle_region: Callback<String>,
) -> impl IntoView {
    view! {
        {move || {
            let topo = topology.get();
            let origins = cloud_contributor_origins(&topo);
            let active_regions = topo.regions.clone();
            let active_count = active_regions.len();
            let (n_min, n_max) = topology_node_count(&topo);
            let label = format!(
                "DEPLOYMENT PREVIEW · {} POP{} · {}–{} NODES · CLICK ANY REGION TO TOGGLE",
                active_count,
                if active_count == 1 { "" } else { "S" },
                n_min,
                n_max
            );
            let aria = format!("Interactive deployment design map with {active_count} active regions");

            view! {
                <WorldMapViewport label=label aria_label=aria interactive=true>
                    <svg class="network-links" viewBox="0 0 1000 500" preserveAspectRatio="none" aria-hidden="true">
                        {origins.iter().enumerate().map(|(idx, origin_reg)| {
                            let origin_xy = region_coordinates(origin_reg)
                                .map(|(lat, lon, _)| project_region_percent(lat, lon));
                            let link_cls = if idx == 0 { "network-link primary" } else { "network-link warm" };
                            origin_xy.map(|(ox, oy)| {
                                active_regions.iter().filter_map(|r| {
                                    if &r.region == origin_reg || r.paused {
                                        return None;
                                    }
                                    let (lat, lon, _) = region_coordinates(&r.region)?;
                                    let (dx, dy) = project_region_percent(lat, lon);
                                    let x1 = ox * 10.0;
                                    let y1 = oy * 5.0;
                                    let x2 = dx * 10.0;
                                    let y2 = dy * 5.0;
                                    let mx = (x1 + x2) * 0.5;
                                    let arc_lift = ((x2 - x1).abs() * 0.14).min(65.0) + (idx as f64 * 12.0);
                                    let my = (y1 + y2) * 0.5 - arc_lift;
                                    let d = format!("M {x1:.1} {y1:.1} Q {mx:.1} {my:.1} {x2:.1} {y2:.1}");
                                    Some(view! { <path class=link_cls d=d /> })
                                }).collect_view()
                            })
                        }).collect_view()}
                    </svg>
                    {SUPPORTED_REGIONS.into_iter().filter_map(|(id, full_label)| {
                        let (lat, lon, city) = region_coordinates(id)?;
                        let (left, top) = project_region_percent(lat, lon);
                        let active_entry = active_regions.iter().find(|r| r.region == id).cloned();
                        let is_primary = topo.contributor.region == id;
                        let is_vpu = active_entry.as_ref().is_some_and(|r| r.transcode)
                            || (is_primary && topo.contributor.transcode);
                        let reg_click = id.to_owned();

                        if let Some(r) = active_entry {
                            let cls = if is_primary {
                                "map-node healthy origin designer-pin"
                            } else if is_vpu {
                                "map-node healthy origin-dim designer-pin"
                            } else {
                                "map-node healthy designer-pin"
                            };
                            let pin_text = if is_primary {
                                format!("{city} ◆ · {}f/{}e", r.forwarders, r.edges_min)
                            } else if is_vpu {
                                format!("{city} · VPU · {}f/{}e", r.forwarders, r.edges_min)
                            } else {
                                format!("{city} · {}f/{}e", r.forwarders, r.edges_min)
                            };
                            let title = if is_primary {
                                format!("{full_label} ({id}) · Primary contributor origin · {}f/{}–{}e", r.forwarders, r.edges_min, r.edges_max)
                            } else {
                                format!("{full_label} ({id}) · Click to remove · {}f/{}–{}e", r.forwarders, r.edges_min, r.edges_max)
                            };
                            Some(view! {
                                <button
                                    type="button"
                                    class=cls
                                    style=format!("left:{left:.3}%;top:{top:.3}%")
                                    title=title
                                    on:click=move |_| on_toggle_region.run(reg_click.clone())
                                >
                                    <i></i><span>{pin_text}</span>
                                </button>
                            }.into_any())
                        } else {
                            Some(view! {
                                <button
                                    type="button"
                                    class="map-node ghost designer-pin"
                                    style=format!("left:{left:.3}%;top:{top:.3}%")
                                    title=format!("Add {full_label} ({id}) to deployment")
                                    on:click=move |_| on_toggle_region.run(reg_click.clone())
                                >
                                    <i></i><span>{format!("+ {city}")}</span>
                                </button>
                            }.into_any())
                        }
                    }).collect_view()}
                </WorldMapViewport>
            }
        }}
    }
}

#[component]
pub fn DeployPage(session: CloudSession) -> impl IntoView {
    let default_kind = if session.surface == AppSurface::CustomerApp {
        "byo"
    } else {
        "hosted"
    };
    let (selected_recipe, set_selected_recipe) = signal(Some(CloudPresetId::Transatlantic));
    let (design_topo, set_design_topo) =
        signal(preset_topology(CloudPresetId::Transatlantic, None));
    let (cloud_name, set_cloud_name) = signal("transatlantic".to_owned());
    let (cloud_kind, set_cloud_kind) = signal(default_kind.to_owned());
    let (watchdog_hours, set_watchdog_hours) = signal(4_u32);
    let (selected_agent, set_selected_agent) = signal(String::new());
    let (selected_connection, set_selected_connection) = signal(String::new());
    let (conn_label, set_conn_label) = signal("my-linode".to_owned());
    let (conn_token, set_conn_token) = signal(String::new());
    let (conn_max_hourly, set_conn_max_hourly) = signal("3.0".to_owned());
    let (conn_spend_cap, set_conn_spend_cap) = signal("100".to_owned());
    let (conn_agent_id, set_conn_agent_id) = signal(String::new());
    let (conn_busy, set_conn_busy) = signal(false);
    let (editing_cloud_id, set_editing_cloud_id) = signal(None::<String>);
    let (new_project_name, set_new_project_name) = signal(String::new());
    let (action_notice, set_action_notice) = signal(None::<(String, bool)>);
    let (teardown_confirm, set_teardown_confirm) = signal(String::new());
    let (delete_confirm, set_delete_confirm) = signal(String::new());
    let (launch_pick, set_launch_pick) = signal(String::new());

    // Auto-poll project clouds, jobs, and pending Linode verifications.
    Interval::new(4_000, move || {
        if session.me.get_untracked().is_none() {
            return;
        }
        let proj = session.selected_project.get_untracked();
        let any_busy_cloud = session.clouds.get_untracked().iter().any(|c| {
            matches!(
                c.status.as_str(),
                "deploying" | "scaling" | "upgrading" | "tearing_down"
            )
        });
        let any_active_job = session
            .jobs
            .get_untracked()
            .iter()
            .any(|j| matches!(j.status.as_str(), "queued" | "claimed" | "running"));
        let any_pending_conn = session
            .linode_connections
            .get_untracked()
            .iter()
            .any(|c| c.status == "pending" && c.revoked_at.is_none());
        if any_pending_conn {
            let base = session.api_base.get_untracked();
            spawn_local(async move {
                if let Ok(lc) =
                    api_get::<ListEnvelope<LinodeConnection>>(&base, "/v1/linode/connections").await
                {
                    session.set_linode_connections.set(lc.items);
                }
            });
        }
        if !proj.is_empty() && (any_busy_cloud || any_active_job) {
            spawn_local(async move {
                load_project_resources(session, proj).await;
            });
        }
    })
    .forget();

    let toggle_design_region = Callback::new(move |region: String| {
        let mut changed = false;
        set_design_topo.update(|t| {
            changed = topology_toggle_region(t, &region);
        });
        if changed {
            set_selected_recipe.set(None);
        } else {
            set_action_notice.set(Some((
                format!(
                    "Cannot remove origin region '{}'; switch Contributor Origin first.",
                    region
                ),
                true,
            )));
        }
    });

    let apply_recipe = move |p: CloudPresetId| {
        let origin_hint = design_topo.get_untracked().contributor.region;
        let topo = preset_topology(
            p,
            if p == CloudPresetId::Starter {
                Some(&origin_hint)
            } else {
                None
            },
        );
        set_selected_recipe.set(Some(p));
        set_design_topo.set(topo);
        if editing_cloud_id.get_untracked().is_none() {
            set_cloud_name.set(p.as_str().to_owned());
        }
        set_action_notice.set(None);
    };

    let submit_design = move |deploy_now: bool| {
        let proj = session.selected_project.get_untracked();
        if proj.is_empty() {
            set_action_notice.set(Some(("Select or create a project first.".to_owned(), true)));
            return;
        }
        let topology = design_topo.get_untracked();
        if topology.regions.is_empty() {
            set_action_notice.set(Some(("Add at least one region to the deployment.".to_owned(), true)));
            return;
        }
        let kind = cloud_kind.get_untracked();
        let wd = watchdog_hours.get_untracked().clamp(1, 6);
        let caps = recommended_caps(&topology);
        let base = session.api_base.get_untracked();
        let edit_id = editing_cloud_id.get_untracked();

        if let Some(cid) = edit_id {
            spawn_local(async move {
                set_action_notice.set(Some(("Saving deployment design…".to_owned(), false)));
                let upd = CloudUpdateRequest {
                    caps: Some(caps.clone()),
                };
                if let Err(err) = api_patch::<CloudUpdateRequest, serde_json::Value>(
                    &base,
                    &format!("/v1/projects/{proj}/clouds/{cid}"),
                    &upd,
                )
                .await
                {
                    set_action_notice.set(Some((format!("Could not update cloud caps: {err}"), true)));
                    return;
                }
                let cap_req = CloudCapacityPutRequest {
                    contributor: Some(topology.contributor.clone()),
                    regions: topology.regions.clone(),
                };
                match api_put::<CloudCapacityPutRequest, serde_json::Value>(
                    &base,
                    &format!("/v1/projects/{proj}/clouds/{cid}/capacity"),
                    &cap_req,
                )
                .await
                {
                    Ok(_) => {
                        set_editing_cloud_id.set(None);
                        if deploy_now {
                            let deploy_req = CloudDeployRequest {
                                watchdog_hours: if kind == "hosted" { None } else { Some(wd) },
                            };
                            match api_post::<CloudDeployRequest, serde_json::Value>(
                                &base,
                                &format!("/v1/projects/{proj}/clouds/{cid}/deploy"),
                                &deploy_req,
                            )
                            .await
                            {
                                Ok(_) => set_action_notice.set(Some((
                                    format!("Saved design & queued deploy for {cid}."),
                                    false,
                                ))),
                                Err(err) => set_action_notice.set(Some((
                                    format!("Design saved, deploy failed: {err}"),
                                    true,
                                ))),
                            }
                        } else {
                            set_action_notice.set(Some((
                                format!("Updated topology design for {cid}."),
                                false,
                            )));
                        }
                        load_project_resources(session, proj).await;
                    }
                    Err(err) => set_action_notice.set(Some((err, true))),
                }
            });
            return;
        }

        let name = sanitize_cloud_name(&cloud_name.get_untracked());
        if name.is_empty() {
            set_action_notice.set(Some((
                "Enter a cloud name (lowercase letters, digits, . _ -).".to_owned(),
                true,
            )));
            return;
        }
        set_cloud_name.set(name.clone());
        let agent_val = selected_agent.get_untracked();
        let conn_pick = selected_connection.get_untracked();
        let resolved_conn_id = if kind == "byo" {
            let conns = session.linode_connections.get_untracked();
            if !conn_pick.is_empty() && conns.iter().any(|c| c.id == conn_pick && c.usable) {
                Some(conn_pick)
            } else if agent_val.is_empty() {
                conns.into_iter().find(|c| c.usable).map(|c| c.id)
            } else {
                None
            }
        } else {
            None
        };

        spawn_local(async move {
            set_action_notice.set(Some((format!("Creating cloud '{name}'…"), false)));
            let req = CloudCreateRequest {
                name: name.clone(),
                kind: kind.clone(),
                agent_id: if resolved_conn_id.is_some() || agent_val.is_empty() {
                    None
                } else {
                    Some(agent_val)
                },
                linode_connection_id: resolved_conn_id,
                topology,
                caps,
            };
            match api_post::<CloudCreateRequest, CloudItem>(
                &base,
                &format!("/v1/projects/{proj}/clouds"),
                &req,
            )
            .await
            {
                Ok(created) => {
                    if deploy_now {
                        let deploy_req = CloudDeployRequest {
                            watchdog_hours: if kind == "hosted" { None } else { Some(wd) },
                        };
                        match api_post::<CloudDeployRequest, serde_json::Value>(
                            &base,
                            &format!("/v1/projects/{proj}/clouds/{}/deploy", created.id),
                            &deploy_req,
                        )
                        .await
                        {
                            Ok(_) => set_action_notice.set(Some((
                                format!(
                                    "Created & queued deploy for '{}' ({})",
                                    created.name, created.id
                                ),
                                false,
                            ))),
                            Err(err) => set_action_notice.set(Some((
                                format!("Draft '{}' created, deploy failed: {err}", created.name),
                                true,
                            ))),
                        }
                    } else {
                        set_action_notice.set(Some((
                            format!("Saved draft cloud '{}' ({})", created.name, created.id),
                            false,
                        )));
                    }
                    load_project_resources(session, proj).await;
                }
                Err(err) => set_action_notice.set(Some((err, true))),
            }
        });
    };

    let trigger_region_power = move |cloud_id: String, region: String, enabled: bool| {
        let proj = session.selected_project.get_untracked();
        let base = session.api_base.get_untracked();
        if proj.is_empty() || region.is_empty() {
            return;
        }
        spawn_local(async move {
            let verb = if enabled { "Launching / waking" } else { "Sleeping ($0/h)" };
            set_action_notice.set(Some((format!("{verb} {region}…"), false)));
            let req = CloudRegionPowerRequest { enabled };
            match api_post::<CloudRegionPowerRequest, serde_json::Value>(
                &base,
                &format!("/v1/projects/{proj}/clouds/{cloud_id}/regions/{region}/power"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    let done = if enabled {
                        format!("Queued region launch / wake for {region}.")
                    } else {
                        format!("Queued region sleep ($0/h) for {region}.")
                    };
                    set_action_notice.set(Some((done, false)));
                    load_project_resources(session, proj).await;
                }
                Err(err) => set_action_notice.set(Some((err, true))),
            }
        });
    };

    let add_region_to_stopped_cloud = move |cloud: CloudItem, region: String| {
        let proj = session.selected_project.get_untracked();
        let base = session.api_base.get_untracked();
        if proj.is_empty() || region.is_empty() {
            return;
        }
        let mut next_topo = cloud.topology.clone();
        if !next_topo.regions.iter().any(|r| r.region == region) {
            next_topo.regions.push(default_region_capacity(&region));
        }
        let next_caps = recommended_caps(&next_topo);
        let cid = cloud.id.clone();
        spawn_local(async move {
            set_action_notice.set(Some((format!("Adding {region} to '{}'…", cloud.name), false)));
            let upd = CloudUpdateRequest {
                caps: Some(next_caps),
            };
            let _ = api_patch::<CloudUpdateRequest, serde_json::Value>(
                &base,
                &format!("/v1/projects/{proj}/clouds/{cid}"),
                &upd,
            )
            .await;
            let req = CloudCapacityPutRequest {
                contributor: None,
                regions: next_topo.regions,
            };
            match api_put::<CloudCapacityPutRequest, serde_json::Value>(
                &base,
                &format!("/v1/projects/{proj}/clouds/{cid}/capacity"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    set_action_notice.set(Some((
                        format!("Added {region} to '{}' (ready to deploy).", cloud.name),
                        false,
                    )));
                    load_project_resources(session, proj).await;
                }
                Err(err) => set_action_notice.set(Some((err, true))),
            }
        });
    };

    let connect_linode = move |_| {
        let label = conn_label.get_untracked().trim().to_owned();
        let raw_tok = conn_token.get_untracked();
        if label.is_empty() {
            set_action_notice.set(Some(("Enter a label for the Linode connection (e.g. my-linode).".to_owned(), true)));
            return;
        }
        let managed = session.managed_agents.get_untracked();
        let chosen_id = conn_agent_id.get_untracked();
        let Some(agent) = managed
            .iter()
            .find(|a| !chosen_id.is_empty() && a.id == chosen_id)
            .or_else(|| managed.iter().find(|a| a.online))
            .or_else(|| managed.first())
            .cloned()
        else {
            set_action_notice.set(Some((
                "No managed orchestrator with an X25519 sealing key is enrolled yet.".to_owned(),
                true,
            )));
            return;
        };
        let org_id = {
            let proj_id = session.selected_project.get_untracked();
            session
                .projects
                .get_untracked()
                .into_iter()
                .find(|p| p.id == proj_id)
                .map(|p| p.org_id)
                .or_else(|| {
                    session
                        .me
                        .get_untracked()
                        .and_then(|m| m.orgs.into_iter().next().map(|o| o.org.id))
                })
                .unwrap_or_default()
        };
        if org_id.is_empty() {
            set_action_notice.set(Some(("No organisation found for current session.".to_owned(), true)));
            return;
        }
        let max_hourly = conn_max_hourly
            .get_untracked()
            .trim()
            .parse::<f64>()
            .unwrap_or(3.0)
            .clamp(0.1, 25.0);
        let spend_cap = conn_spend_cap
            .get_untracked()
            .trim()
            .parse::<f64>()
            .unwrap_or(100.0)
            .clamp(1.0, 5000.0);
        let base = session.api_base.get_untracked();
        // Clear plaintext immediately before async work begins.
        set_conn_token.set(String::new());
        set_conn_busy.set(true);

        spawn_local(async move {
            set_action_notice.set(Some((
                format!("Sealing Linode token in browser to {} ({})…", agent.name, agent.key_id),
                false,
            )));
            match seal_linode_token_browser(&agent.public_key, &org_id, &raw_tok).await {
                Ok(sealed) => {
                    let req = LinodeConnectionCreateRequest {
                        org_id: Some(org_id),
                        label: label.clone(),
                        agent_id: agent.id.clone(),
                        key_id: agent.key_id.clone(),
                        sealed,
                        spend_cap_usd: spend_cap,
                        max_hourly_usd: max_hourly,
                    };
                    match api_post::<LinodeConnectionCreateRequest, LinodeConnection>(
                        &base,
                        "/v1/linode/connections",
                        &req,
                    )
                    .await
                    {
                        Ok(created) => {
                            set_selected_connection.set(created.id.clone());
                            set_cloud_kind.set("byo".to_owned());
                            set_action_notice.set(Some((
                                format!(
                                    "Connected '{}' ({}) — orchestrator '{}' is verifying Linode permissions…",
                                    created.label, created.id, agent.name
                                ),
                                false,
                            )));
                            if let Ok(lc) = api_get::<ListEnvelope<LinodeConnection>>(
                                &base,
                                "/v1/linode/connections",
                            )
                            .await
                            {
                                session.set_linode_connections.set(lc.items);
                            }
                        }
                        Err(err) => set_action_notice.set(Some((err, true))),
                    }
                }
                Err(err) => set_action_notice.set(Some((err, true))),
            }
            set_conn_busy.set(false);
        });
    };

    let create_project = move |_| {
        let name = new_project_name.get_untracked().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = ProjectCreateRequest {
                name,
                region_hint: Some("us-east".to_owned()),
            };
            match api_post::<ProjectCreateRequest, CloudProject>(&base, "/v1/projects", &req).await
            {
                Ok(p) => {
                    set_new_project_name.set(String::new());
                    set_action_notice
                        .set(Some((format!("Created project '{}'", p.name), false)));
                    refresh_cloud_session(session);
                }
                Err(err) => set_action_notice.set(Some((err, true))),
            }
        });
    };

    view! {
        <div class="cloud-page">
            {move || {
                if session.me.get().is_none() {
                    return view! {
                        <section class="panel cloud-panel">
                            <div class="panel-head">
                                <div>
                                    <h2>"Sign in to provision clouds"</h2>
                                    <p class="panel-sub">"Connect your Wavey ID (Zeroth) or account session on the Account & Billing page to design deployments, launch regions, and manage Needletail meshes."</p>
                                </div>
                                <a class="action-button" href="#account">"Open Account & Sign In"</a>
                            </div>
                        </section>
                    }.into_any();
                }

                view! {
                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Project & Orchestrator Agents"</h2>
                                <p class="panel-sub">"Keep a lightweight orchestrator online ($0.015/h) to launch recipes, custom meshes, or individual regions on demand."</p>
                            </div>
                            <button
                                class="refresh-button"
                                disabled=move || session.busy.get()
                                on:click=move |_| refresh_cloud_session(session)
                            >
                                {move || if session.busy.get() { "Syncing…" } else { "Reload Cloud" }}
                            </button>
                        </div>
                        <div class="cloud-toolbar">
                            <label class="cloud-field">
                                <span>"Project"</span>
                                <select
                                    class="cloud-input"
                                    prop:value=move || session.selected_project.get()
                                    on:change=move |ev| {
                                        let id = event_target_value(&ev);
                                        session.set_selected_project.set(id.clone());
                                        spawn_local(async move {
                                            load_project_resources(session, id).await;
                                        });
                                    }
                                >
                                    {move || session.projects.get().into_iter().map(|p| view! {
                                        <option value=p.id.clone()>{format!("{} ({})", p.name, p.slug)}</option>
                                    }).collect_view()}
                                </select>
                            </label>
                            <label class="cloud-field">
                                <span>"New project"</span>
                                <div class="cloud-inline">
                                    <input
                                        class="cloud-input"
                                        placeholder="studio-prod"
                                        prop:value=move || new_project_name.get()
                                        on:input=move |ev| set_new_project_name.set(event_target_value(&ev))
                                    />
                                    <button class="action-button" on:click=create_project>"Create"</button>
                                </div>
                            </label>
                        </div>
                        <div class="agent-strip">
                            {move || {
                                let list = session.agents.get();
                                if list.is_empty() {
                                    view! { <span class="muted">"No wavey-agent daemons enrolled yet. Run scripts/linode-orchestrator-bootstrap.py and enrol wavey-agent."</span> }.into_any()
                                } else {
                                    list.into_iter().filter(|a| a.revoked_at.is_none()).map(|a| {
                                        let tone = if a.online { "ok" } else { "warn" };
                                        let host = a.host.unwrap_or_else(|| "unknown-host".to_owned());
                                        view! {
                                            <span class=format!("status-pill {tone}")>
                                                {format!("{} ({}) · {} · {}", a.name, a.kind, if a.online { "online · ready" } else { "offline" }, host)}
                                            </span>
                                        }
                                    }).collect_view().into_any()
                                }
                            }}
                        </div>
                    </section>

                    {move || action_notice.get().map(|(msg, is_err)| view! {
                        <div class=if is_err { "cloud-banner bad" } else { "cloud-banner ok" }>{msg}</div>
                    })}

                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Private Cloud — Connect Your Linode Account"</h2>
                                <p class="panel-sub">"Provision isolated Needletail meshes directly in your own Linode account. Your Personal Access Token is encrypted in your browser (X25519 + AES-256-GCM) to the orchestrator's public key — Wavey API never sees the plaintext."</p>
                            </div>
                        </div>

                        {move || {
                            let active_conns: Vec<LinodeConnection> = session
                                .linode_connections
                                .get()
                                .into_iter()
                                .filter(|c| c.revoked_at.is_none())
                                .collect();
                            if active_conns.is_empty() {
                                view! { <p class="muted" style="margin-top: 8px;">"No Linode accounts connected yet. Paste a Linode Personal Access Token (Linodes, Firewalls, Account read/write) below to enable self-service private cloud provisioning."</p> }.into_any()
                            } else {
                                view! {
                                    <div class="region-power-strip">
                                        {active_conns.into_iter().map(|c| {
                                            let tone = match c.status.as_str() {
                                                "verified" => "ok",
                                                "pending" => "warn",
                                                "failed" => "bad",
                                                _ => "muted",
                                            };
                                            let acct = c.account_label.clone().unwrap_or_else(|| "verifying…".to_owned());
                                            let cid_verify = c.id.clone();
                                            let cid_rev = c.id.clone();
                                            let clabel_rev = c.label.clone();
                                            view! {
                                                <div class="region-power-chip">
                                                    <div>
                                                        <strong>{c.label.clone()}</strong>
                                                        <span class=format!("status-pill {tone}") style="margin-left: 6px;">{c.status.clone()}</span>
                                                        <div class="mono muted">
                                                            {format!(
                                                                "{acct} · cap ${:.2}/h / ${:.0} · agent {}",
                                                                c.max_hourly_usd,
                                                                c.spend_cap_usd,
                                                                c.agent_name.clone().unwrap_or_else(|| c.agent_id.clone())
                                                            )}
                                                        </div>
                                                        {c.verify_error.clone().map(|e| view! {
                                                            <div class="mono" style="color: var(--red-bright); margin-top: 2px;">{e}</div>
                                                        })}
                                                    </div>
                                                    <div class="cloud-inline">
                                                        {(c.status != "verified").then(|| {
                                                            let cid = cid_verify.clone();
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="action-button"
                                                                    on:click=move |_| {
                                                                        let base = session.api_base.get_untracked();
                                                                        let cid = cid.clone();
                                                                        spawn_local(async move {
                                                                            match api_post_empty(&base, &format!("/v1/linode/connections/{cid}/verify")).await {
                                                                                Ok(_) => {
                                                                                    set_action_notice.set(Some(("Re-verification queued on orchestrator.".to_owned(), false)));
                                                                                    if let Ok(lc) = api_get::<ListEnvelope<LinodeConnection>>(&base, "/v1/linode/connections").await {
                                                                                        session.set_linode_connections.set(lc.items);
                                                                                    }
                                                                                }
                                                                                Err(e) => set_action_notice.set(Some((e, true))),
                                                                            }
                                                                        });
                                                                    }
                                                                >"Verify"</button>
                                                            }
                                                        })}
                                                        <button
                                                            type="button"
                                                            class="action-button danger"
                                                            on:click=move |_| {
                                                                let base = session.api_base.get_untracked();
                                                                let cid = cid_rev.clone();
                                                                let lbl = clabel_rev.clone();
                                                                spawn_local(async move {
                                                                    match api_delete(&base, &format!("/v1/linode/connections/{cid}")).await {
                                                                        Ok(_) => {
                                                                            set_action_notice.set(Some((format!("Revoked Linode connection '{lbl}'."), false)));
                                                                            if let Ok(lc) = api_get::<ListEnvelope<LinodeConnection>>(&base, "/v1/linode/connections").await {
                                                                                session.set_linode_connections.set(lc.items);
                                                                            }
                                                                        }
                                                                        Err(e) => set_action_notice.set(Some((e, true))),
                                                                    }
                                                                });
                                                            }
                                                        >"Revoke"</button>
                                                    </div>
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }
                        }}

                        <div class="cloud-form-grid">
                            <label class="cloud-field">
                                <span>"Connection label"</span>
                                <input
                                    class="cloud-input"
                                    placeholder="e.g. acme-linode"
                                    prop:value=move || conn_label.get()
                                    on:input=move |ev| set_conn_label.set(event_target_value(&ev))
                                />
                            </label>
                            <label class="cloud-field">
                                <span>"Linode Personal Access Token (sealed in browser)"</span>
                                <input
                                    class="cloud-input"
                                    type="password"
                                    autocomplete="off"
                                    placeholder="64-char Linode API token"
                                    prop:value=move || conn_token.get()
                                    on:input=move |ev| set_conn_token.set(event_target_value(&ev))
                                />
                            </label>
                            <label class="cloud-field">
                                <span>"Managed orchestrator"</span>
                                <select
                                    class="cloud-input"
                                    prop:value=move || conn_agent_id.get()
                                    on:change=move |ev| set_conn_agent_id.set(event_target_value(&ev))
                                >
                                    <option value="">"Auto (online managed orchestrator)"</option>
                                    {move || session.managed_agents.get().into_iter().map(|a| view! {
                                        <option value=a.id.clone()>{format!("{} ({} · key {})", a.name, if a.online { "online" } else { "offline" }, &a.key_id[..a.key_id.len().min(8)])}</option>
                                    }).collect_view()}
                                </select>
                            </label>
                            <label class="cloud-field">
                                <span>"Caps (max $/h · spend cap $)"</span>
                                <div class="cloud-inline">
                                    <input
                                        class="cloud-input"
                                        style="width: 90px;"
                                        prop:value=move || conn_max_hourly.get()
                                        on:input=move |ev| set_conn_max_hourly.set(event_target_value(&ev))
                                    />
                                    <input
                                        class="cloud-input"
                                        style="width: 90px;"
                                        prop:value=move || conn_spend_cap.get()
                                        on:input=move |ev| set_conn_spend_cap.set(event_target_value(&ev))
                                    />
                                    <button
                                        type="button"
                                        class="action-button primary"
                                        disabled=move || conn_busy.get()
                                        on:click=connect_linode
                                    >
                                        {move || if conn_busy.get() { "Sealing…" } else { "Seal & Connect" }}
                                    </button>
                                </div>
                            </label>
                        </div>
                    </section>

                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Fixed Recipes & Deployment Designer"</h2>
                                <p class="panel-sub">"Start from a battle-tested recipe or design a custom topology — toggle regions on the map or palette, tune plans & VPU transcoding, then save or deploy."</p>
                            </div>
                            <div class="cloud-inline">
                                {move || match selected_recipe.get() {
                                    Some(p) => view! { <span class="status-pill ok">{format!("Recipe: {}", p.label())}</span> }.into_any(),
                                    None => view! { <span class="status-pill warn">"Custom design"</span> }.into_any(),
                                }}
                                {move || editing_cloud_id.get().map(|cid| view! {
                                    <span class="status-pill warn">{format!("Editing {cid}")}</span>
                                    <button
                                        type="button"
                                        class="action-button"
                                        on:click=move |_| {
                                            set_editing_cloud_id.set(None);
                                            set_action_notice.set(None);
                                        }
                                    >"Cancel edit"</button>
                                })}
                            </div>
                        </div>

                        <div class="preset-grid">
                            {CloudPresetId::ALL.into_iter().map(|p| {
                                let active = move || selected_recipe.get() == Some(p);
                                let preview = preset_topology(p, None);
                                let (pn_min, pn_max) = topology_node_count(&preview);
                                let (ph_min, ph_max) = topology_hourly_usd(&preview);
                                let nodes_txt = if pn_min == pn_max {
                                    format!("{pn_min} nodes")
                                } else {
                                    format!("{pn_min}–{pn_max} nodes")
                                };
                                let cost_txt = if (ph_min - ph_max).abs() < 0.001 {
                                    format!("${ph_min:.2}/h")
                                } else {
                                    format!("${ph_min:.2}–${ph_max:.2}/h")
                                };
                                view! {
                                    <button
                                        type="button"
                                        class=move || if active() { "preset-card on" } else { "preset-card" }
                                        on:click=move |_| apply_recipe(p)
                                    >
                                        <div class="preset-card-head">
                                            <span class="preset-title">{p.label()}</span>
                                            <span class="preset-badge">{p.badge()}</span>
                                        </div>
                                        <span class="preset-summary">{p.summary()}</span>
                                        <span class="preset-meta">{format!("{nodes_txt} · {cost_txt}")}</span>
                                    </button>
                                }
                            }).collect_view()}
                        </div>

                        <div class="cloud-form-grid">
                            <label class="cloud-field">
                                <span>"Cloud name"</span>
                                <input
                                    class="cloud-input"
                                    disabled=move || editing_cloud_id.get().is_some()
                                    placeholder="e.g. global-4k"
                                    prop:value=move || cloud_name.get()
                                    on:input=move |ev| set_cloud_name.set(event_target_value(&ev))
                                />
                            </label>
                            <label class="cloud-field">
                                <span>"Deployment mode"</span>
                                <select
                                    class="cloud-input"
                                    disabled=move || editing_cloud_id.get().is_some()
                                    prop:value=move || cloud_kind.get()
                                    on:change=move |ev| set_cloud_kind.set(event_target_value(&ev))
                                >
                                    <option value="hosted">"Wavey Cloud Hosted (indefinite)"</option>
                                    <option value="byo">"Private Cloud — Your Linode Account (BYO)"</option>
                                </select>
                            </label>
                            {move || (cloud_kind.get() == "byo").then(|| {
                                let usable_conns: Vec<LinodeConnection> = session
                                    .linode_connections
                                    .get()
                                    .into_iter()
                                    .filter(|c| c.usable)
                                    .collect();
                                let default_cid = usable_conns.first().map(|c| c.id.clone()).unwrap_or_default();
                                let usable_ids: Vec<String> = usable_conns.iter().map(|c| c.id.clone()).collect();
                                view! {
                                    <label class="cloud-field">
                                        <span>"Linode account connection"</span>
                                        <select
                                            class="cloud-input"
                                            disabled=move || editing_cloud_id.get().is_some()
                                            prop:value=move || {
                                                let cur = selected_connection.get();
                                                if usable_ids.iter().any(|x| x == &cur) {
                                                    cur
                                                } else {
                                                    default_cid.clone()
                                                }
                                            }
                                            on:change=move |ev| set_selected_connection.set(event_target_value(&ev))
                                        >
                                            {if usable_conns.is_empty() {
                                                view! { <option value="">"Connect & verify a Linode account above (or choose BYO agent)"</option> }.into_any()
                                            } else {
                                                usable_conns.into_iter().map(|c| {
                                                    let acct = c.account_label.unwrap_or_else(|| c.label.clone());
                                                    view! {
                                                        <option value=c.id.clone()>{format!("{} ({acct} · max ${:.2}/h)", c.label, c.max_hourly_usd)}</option>
                                                    }
                                                }).collect_view().into_any()
                                            }}
                                        </select>
                                    </label>
                                    <label class="cloud-field">
                                        <span>"Lab watchdog (hours)"</span>
                                        <select
                                            class="cloud-input"
                                            prop:value=move || watchdog_hours.get().to_string()
                                            on:change=move |ev| {
                                                if let Ok(v) = event_target_value(&ev).parse::<u32>() {
                                                    set_watchdog_hours.set(v.clamp(1, 6));
                                                }
                                            }
                                        >
                                            <option value="1">"1 hour"</option>
                                            <option value="2">"2 hours"</option>
                                            <option value="4">"4 hours"</option>
                                            <option value="6">"6 hours (max)"</option>
                                        </select>
                                    </label>
                                }
                            })}
                            <label class="cloud-field">
                                <span>"Orchestrator agent"</span>
                                <select
                                    class="cloud-input"
                                    disabled=move || editing_cloud_id.get().is_some()
                                    prop:value=move || selected_agent.get()
                                    on:change=move |ev| set_selected_agent.set(event_target_value(&ev))
                                >
                                    <option value="">"Auto (latest online agent)"</option>
                                    {move || session.agents.get().into_iter().filter(|a| a.revoked_at.is_none()).map(|a| view! {
                                        <option value=a.id.clone()>{format!("{} ({} · {})", a.name, a.kind, if a.online { "online" } else { "offline" })}</option>
                                    }).collect_view()}
                                </select>
                            </label>
                            <label class="cloud-field">
                                <span>"Contributor origin"</span>
                                <select
                                    class="cloud-input"
                                    prop:value=move || design_topo.get().contributor.region
                                    on:change=move |ev| {
                                        let reg = event_target_value(&ev);
                                        set_design_topo.update(|t| topology_set_origin(t, &reg));
                                        set_selected_recipe.set(None);
                                    }
                                >
                                    {SUPPORTED_REGIONS.into_iter().map(|(id, label)| view! {
                                        <option value=id>{format!("{label} ({id})")}</option>
                                    }).collect_view()}
                                </select>
                            </label>
                            <label class="cloud-field">
                                <span>"Contributor plan"</span>
                                <select
                                    class="cloud-input"
                                    prop:value=move || design_topo.get().contributor.plan
                                    on:change=move |ev| {
                                        let plan = event_target_value(&ev);
                                        set_design_topo.update(|t| t.contributor.plan = plan);
                                        set_selected_recipe.set(None);
                                    }
                                >
                                    {CONTRIBUTOR_PLANS.into_iter().map(|(id, label)| view! {
                                        <option value=id>{format!("{id} · {label}")}</option>
                                    }).collect_view()}
                                </select>
                            </label>
                        </div>

                        <div class="designer-map-wrap">
                            <DesignerMapPreview
                                topology=design_topo
                                on_toggle_region=toggle_design_region
                            />
                        </div>

                        <div class="designer-palette">
                            {REGION_GROUPS.into_iter().map(|(group_name, regs)| {
                                view! {
                                    <div class="designer-palette-group">
                                        <span class="origin-filter-label">{group_name}</span>
                                        <div class="designer-chip-row">
                                            {regs.iter().map(|&reg_id| {
                                                let city = region_short_city(reg_id);
                                                let reg_owned = reg_id.to_owned();
                                                let reg_check = reg_id.to_owned();
                                                let reg_orig = reg_id.to_owned();
                                                view! {
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            let t = design_topo.get();
                                                            if t.contributor.region == reg_orig {
                                                                "designer-region-chip origin"
                                                            } else if t.regions.iter().any(|r| r.region == reg_check) {
                                                                "designer-region-chip active"
                                                            } else {
                                                                "designer-region-chip"
                                                            }
                                                        }
                                                        on:click=move |_| toggle_design_region.run(reg_owned.clone())
                                                    >
                                                        {move || {
                                                            let t = design_topo.get();
                                                            if t.contributor.region == reg_id {
                                                                format!("◆ {city}")
                                                            } else if t.regions.iter().any(|r| r.region == reg_id) {
                                                                format!("✓ {city}")
                                                            } else {
                                                                format!("+ {city}")
                                                            }
                                                        }}
                                                    </button>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>

                        <div class="table-wrap designer-table-wrap">
                            <table class="data-table designer-table">
                                <thead>
                                    <tr>
                                        <th>"Region PoP"</th>
                                        <th>"Forwarders"</th>
                                        <th>"Edges (Min / Max)"</th>
                                        <th>"Forwarder Plan"</th>
                                        <th>"Edge Plan"</th>
                                        <th>"VPU"</th>
                                        <th>"PoP $/h"</th>
                                        <th>""</th>
                                    </tr>
                                </thead>
                                <tbody>
                                    <For
                                        each=move || {
                                            design_topo
                                                .get()
                                                .regions
                                                .into_iter()
                                                .map(|r| r.region)
                                                .collect::<Vec<_>>()
                                        }
                                        key=|reg_id| reg_id.clone()
                                        children=move |reg_id| {
                                            let city = region_short_city(&reg_id);
                                            let reg_is_orig = reg_id.clone();
                                            let reg_orig_btn = reg_id.clone();
                                            let reg_f_val = reg_id.clone();
                                            let reg_f_dec_dis = reg_id.clone();
                                            let reg_f_dec = reg_id.clone();
                                            let reg_f_inc_dis = reg_id.clone();
                                            let reg_f_inc = reg_id.clone();
                                            let reg_emin_val = reg_id.clone();
                                            let reg_emin_dec_dis = reg_id.clone();
                                            let reg_emin_dec = reg_id.clone();
                                            let reg_emin_inc_dis = reg_id.clone();
                                            let reg_emin_inc = reg_id.clone();
                                            let reg_emax_val = reg_id.clone();
                                            let reg_emax_dec_dis = reg_id.clone();
                                            let reg_emax_dec = reg_id.clone();
                                            let reg_emax_inc_dis = reg_id.clone();
                                            let reg_emax_inc = reg_id.clone();
                                            let reg_fplan_val = reg_id.clone();
                                            let reg_fplan_chg = reg_id.clone();
                                            let reg_eplan_val = reg_id.clone();
                                            let reg_eplan_chg = reg_id.clone();
                                            let reg_vpu_chk = reg_id.clone();
                                            let reg_vpu_lbl = reg_id.clone();
                                            let reg_vpu_chg = reg_id.clone();
                                            let reg_cost = reg_id.clone();
                                            let reg_rem_dis = reg_id.clone();
                                            let reg_rem_title = reg_id.clone();
                                            let reg_rem = reg_id.clone();

                                            view! {
                                                <tr>
                                                    <td>
                                                        <div class="designer-pop-cell">
                                                            <strong>{city}</strong>
                                                            <span class="mono muted">{reg_id.clone()}</span>
                                                            {move || {
                                                                let is_origin = design_topo.get().contributor.region == reg_is_orig;
                                                                if is_origin {
                                                                    view! { <span class="status-pill ok">"Origin"</span> }.into_any()
                                                                } else {
                                                                    let target = reg_orig_btn.clone();
                                                                    view! {
                                                                        <button
                                                                            type="button"
                                                                            class="micro-link-btn"
                                                                            title="Move contributor origin to this region"
                                                                            on:click=move |_| {
                                                                                set_design_topo.update(|t| topology_set_origin(t, &target));
                                                                                set_selected_recipe.set(None);
                                                                            }
                                                                        >"Set origin"</button>
                                                                    }.into_any()
                                                                }
                                                            }}
                                                        </div>
                                                    </td>
                                                    <td>
                                                        <div class="stepper">
                                                            <button
                                                                type="button"
                                                                disabled=move || {
                                                                    design_topo.get().regions.iter().find(|x| x.region == reg_f_dec_dis).is_none_or(|x| x.forwarders <= 2)
                                                                }
                                                                on:click=move |_| {
                                                                    set_design_topo.update(|t| {
                                                                        if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_f_dec) {
                                                                            x.forwarders = x.forwarders.saturating_sub(1).max(2);
                                                                        }
                                                                    });
                                                                    set_selected_recipe.set(None);
                                                                }
                                                            >"−"</button>
                                                            <span class="mono">
                                                                {move || {
                                                                    design_topo.get().regions.iter().find(|x| x.region == reg_f_val).map(|x| x.forwarders).unwrap_or(2)
                                                                }}
                                                            </span>
                                                            <button
                                                                type="button"
                                                                disabled=move || {
                                                                    design_topo.get().regions.iter().find(|x| x.region == reg_f_inc_dis).is_none_or(|x| x.forwarders >= 9)
                                                                }
                                                                on:click=move |_| {
                                                                    set_design_topo.update(|t| {
                                                                        if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_f_inc) {
                                                                            x.forwarders = (x.forwarders + 1).min(9);
                                                                        }
                                                                    });
                                                                    set_selected_recipe.set(None);
                                                                }
                                                            >"+"</button>
                                                        </div>
                                                    </td>
                                                    <td>
                                                        <div class="cloud-inline">
                                                            <div class="stepper" title="Minimum provisioned edges">
                                                                <button
                                                                    type="button"
                                                                    disabled=move || {
                                                                        design_topo.get().regions.iter().find(|x| x.region == reg_emin_dec_dis).is_none_or(|x| x.edges_min <= 1)
                                                                    }
                                                                    on:click=move |_| {
                                                                        set_design_topo.update(|t| {
                                                                            if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_emin_dec) {
                                                                                x.edges_min = x.edges_min.saturating_sub(1).max(1);
                                                                            }
                                                                        });
                                                                        set_selected_recipe.set(None);
                                                                    }
                                                                >"−"</button>
                                                                <span class="mono">
                                                                    {move || {
                                                                        design_topo.get().regions.iter().find(|x| x.region == reg_emin_val).map(|x| x.edges_min).unwrap_or(1)
                                                                    }}
                                                                </span>
                                                                <button
                                                                    type="button"
                                                                    disabled=move || {
                                                                        design_topo.get().regions.iter().find(|x| x.region == reg_emin_inc_dis).is_none_or(|x| x.edges_min >= 16)
                                                                    }
                                                                    on:click=move |_| {
                                                                        set_design_topo.update(|t| {
                                                                            if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_emin_inc) {
                                                                                x.edges_min = (x.edges_min + 1).min(16);
                                                                                if x.edges_max < x.edges_min {
                                                                                    x.edges_max = x.edges_min;
                                                                                }
                                                                            }
                                                                        });
                                                                        set_selected_recipe.set(None);
                                                                    }
                                                                >"+"</button>
                                                            </div>
                                                            <span class="muted">"/"</span>
                                                            <div class="stepper" title="Autoscale maximum edges">
                                                                <button
                                                                    type="button"
                                                                    disabled=move || {
                                                                        design_topo.get().regions.iter().find(|x| x.region == reg_emax_dec_dis).is_none_or(|x| x.edges_max <= x.edges_min)
                                                                    }
                                                                    on:click=move |_| {
                                                                        set_design_topo.update(|t| {
                                                                            if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_emax_dec) {
                                                                                x.edges_max = x.edges_max.saturating_sub(1).max(x.edges_min);
                                                                            }
                                                                        });
                                                                        set_selected_recipe.set(None);
                                                                    }
                                                                >"−"</button>
                                                                <span class="mono">
                                                                    {move || {
                                                                        design_topo.get().regions.iter().find(|x| x.region == reg_emax_val).map(|x| x.edges_max).unwrap_or(1)
                                                                    }}
                                                                </span>
                                                                <button
                                                                    type="button"
                                                                    disabled=move || {
                                                                        design_topo.get().regions.iter().find(|x| x.region == reg_emax_inc_dis).is_none_or(|x| x.edges_max >= 16)
                                                                    }
                                                                    on:click=move |_| {
                                                                        set_design_topo.update(|t| {
                                                                            if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_emax_inc) {
                                                                                x.edges_max = (x.edges_max + 1).min(16);
                                                                            }
                                                                        });
                                                                        set_selected_recipe.set(None);
                                                                    }
                                                                >"+"</button>
                                                            </div>
                                                        </div>
                                                    </td>
                                                    <td>
                                                        <select
                                                            class="cloud-input compact"
                                                            prop:value=move || {
                                                                design_topo.get().regions.iter().find(|x| x.region == reg_fplan_val).map(|x| x.forwarder_plan.clone()).unwrap_or_default()
                                                            }
                                                            on:change=move |ev| {
                                                                let p = event_target_value(&ev);
                                                                set_design_topo.update(|t| {
                                                                    if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_fplan_chg) {
                                                                        x.forwarder_plan = p;
                                                                    }
                                                                });
                                                                set_selected_recipe.set(None);
                                                            }
                                                        >
                                                            {DEDICATED_PLANS.into_iter().map(|(id, _)| view! {
                                                                <option value=id>{id}</option>
                                                            }).collect_view()}
                                                        </select>
                                                    </td>
                                                    <td>
                                                        <select
                                                            class="cloud-input compact"
                                                            prop:value=move || {
                                                                design_topo.get().regions.iter().find(|x| x.region == reg_eplan_val).map(|x| x.edge_plan.clone()).unwrap_or_default()
                                                            }
                                                            on:change=move |ev| {
                                                                let p = event_target_value(&ev);
                                                                set_design_topo.update(|t| {
                                                                    if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_eplan_chg) {
                                                                        x.edge_plan = p;
                                                                    }
                                                                });
                                                                set_selected_recipe.set(None);
                                                            }
                                                        >
                                                            {DEDICATED_PLANS.into_iter().map(|(id, _)| view! {
                                                                <option value=id>{id}</option>
                                                            }).collect_view()}
                                                        </select>
                                                    </td>
                                                    <td>
                                                        <label class="vpu-toggle" title="NETINT Quadra hardware ABR transcoder (+$0.42/h)">
                                                            <input
                                                                type="checkbox"
                                                                prop:checked=move || {
                                                                    design_topo.get().regions.iter().find(|x| x.region == reg_vpu_chk).is_some_and(|x| x.transcode)
                                                                }
                                                                on:change=move |ev| {
                                                                    let checked = event_target_checked(&ev);
                                                                    set_design_topo.update(|t| {
                                                                        if let Some(x) = t.regions.iter_mut().find(|x| x.region == reg_vpu_chg) {
                                                                            x.transcode = checked;
                                                                        }
                                                                        if t.contributor.region == reg_vpu_chg {
                                                                            t.contributor.transcode = checked;
                                                                        }
                                                                        t.transcode_regions = t
                                                                            .regions
                                                                            .iter()
                                                                            .filter(|x| x.transcode)
                                                                            .map(|x| x.region.clone())
                                                                            .collect();
                                                                    });
                                                                    set_selected_recipe.set(None);
                                                                }
                                                            />
                                                            <span class="mono">
                                                                {move || {
                                                                    if design_topo.get().regions.iter().find(|x| x.region == reg_vpu_lbl).is_some_and(|x| x.transcode) {
                                                                        "ON"
                                                                    } else {
                                                                        "off"
                                                                    }
                                                                }}
                                                            </span>
                                                        </label>
                                                    </td>
                                                    <td class="mono">
                                                        {move || {
                                                            let topo = design_topo.get();
                                                            if let Some(r) = topo.regions.iter().find(|x| x.region == reg_cost) {
                                                                let (rh_min, rh_max) = region_hourly_usd(r, &topo.contributor.region);
                                                                if (rh_min - rh_max).abs() < 0.001 {
                                                                    format!("${rh_min:.3}")
                                                                } else {
                                                                    format!("${rh_min:.3}–{rh_max:.3}")
                                                                }
                                                            } else {
                                                                "—".to_owned()
                                                            }
                                                        }}
                                                    </td>
                                                    <td>
                                                        <button
                                                            type="button"
                                                            class="micro-remove-btn"
                                                            disabled=move || {
                                                                let topo = design_topo.get();
                                                                topo.contributor.region == reg_rem_dis || topo.regions.len() <= 1
                                                            }
                                                            title=move || {
                                                                if design_topo.get().contributor.region == reg_rem_title {
                                                                    "Origin region cannot be removed"
                                                                } else {
                                                                    "Remove region"
                                                                }
                                                            }
                                                            on:click=move |_| toggle_design_region.run(reg_rem.clone())
                                                        >"×"</button>
                                                    </td>
                                                </tr>
                                            }
                                        }
                                    />
                                </tbody>
                            </table>
                        </div>

                        <div class="cloud-estimate-bar">
                            <span>
                                {move || {
                                    let current_topo = design_topo.get();
                                    let (n_min, n_max) = topology_node_count(&current_topo);
                                    let (h_min, h_max) = topology_hourly_usd(&current_topo);
                                    let caps_est = recommended_caps(&current_topo);
                                    let monthly_min = (h_min * 730.0).round() as u64;
                                    let region_count = current_topo.regions.len();
                                    format!(
                                        "{} PoP{} · {}–{} nodes · ${:.3}/h – ${:.3}/h (~${}/mo) · cap {}n / ${:.2}/h",
                                        region_count,
                                        if region_count == 1 { "" } else { "s" },
                                        n_min,
                                        n_max,
                                        h_min,
                                        h_max,
                                        monthly_min,
                                        caps_est.max_nodes,
                                        caps_est.max_hourly_usd
                                    )
                                }}
                            </span>
                            <div class="cloud-inline">
                                <button class="action-button" on:click=move |_| submit_design(false)>
                                    {move || if editing_cloud_id.get().is_some() { "Save Changes" } else { "Save Draft" }}
                                </button>
                                <button class="action-button primary" on:click=move |_| submit_design(true)>
                                    {move || if editing_cloud_id.get().is_some() { "Save & Deploy" } else { "Create & Deploy" }}
                                </button>
                            </div>
                        </div>
                    </section>

                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Clouds & Live Region Launcher"</h2>
                                <p class="panel-sub">"Deploy saved clouds, launch or sleep ($0/h) individual regions on demand, scale edges per PoP, or tear down to $0/h."</p>
                            </div>
                        </div>
                        {move || {
                            let list = session.clouds.get();
                            if list.is_empty() {
                                return view! { <p class="muted">"No clouds in this project yet. Pick a fixed recipe or design one above."</p> }.into_any();
                            }
                            view! {
                                <div class="cloud-card-list">
                                    {list.into_iter().map(|c| {
                                        let tone = cloud_status_tone(&c.status);
                                        let status_now = c.status.clone();
                                        let is_running = status_now == "running";
                                        let can_deploy = matches!(status_now.as_str(), "draft" | "down" | "failed");
                                        let can_edit = matches!(status_now.as_str(), "draft" | "down");
                                        let can_teardown = matches!(status_now.as_str(), "running" | "failed" | "deploying");
                                        let can_delete = matches!(status_now.as_str(), "draft" | "down") && c.run_id.is_none();

                                        let watchdog_str = c.watchdog_deadline.clone().unwrap_or_else(|| {
                                            if c.kind == "hosted" {
                                                "indefinite".to_owned()
                                            } else {
                                                "—".to_owned()
                                            }
                                        });
                                        let (est_min, est_max) = topology_hourly_usd(&c.topology);
                                        let price_str = if is_running || c.hourly_usd > 0.0 {
                                            format!("${:.3}/h live", c.hourly_usd)
                                        } else {
                                            format!("$0/h · est ${est_min:.2}–${est_max:.2}/h")
                                        };
                                        let origin_reg = c.topology.contributor.region.clone();
                                        let paused = c.paused_regions.clone();
                                        let regions = c.topology.regions.clone();
                                        let existing_ids: Vec<String> = regions.iter().map(|r| r.region.clone()).collect();
                                        let addable: Vec<(&'static str, &'static str)> = SUPPORTED_REGIONS
                                            .iter()
                                            .copied()
                                            .filter(|(id, _)| !existing_ids.iter().any(|r| r == id))
                                            .collect();
                                        let quick_addable: Vec<(&'static str, &'static str)> = addable.iter().copied().take(6).collect();
                                        let default_add_id = addable
                                            .first()
                                            .map(|(id, _)| (*id).to_owned())
                                            .unwrap_or_default();

                                        let cid_dep = c.id.clone();
                                        let ckind_dep = c.kind.clone();
                                        let c_edit = c.clone();
                                        let c_clone = c.clone();
                                        let cid_td = c.id.clone();
                                        let cname_td = c.name.clone();
                                        let cid_del = c.id.clone();
                                        let cname_del = c.name.clone();
                                        let cid_launch = c.id.clone();
                                        let c_add_stopped = c.clone();

                                        view! {
                                            <article class="cloud-fleet-card">
                                                <div class="cloud-fleet-head">
                                                    <div>
                                                        <div class="cloud-fleet-title">
                                                            <strong>{c.name.clone()}</strong>
                                                            <span class=format!("status-pill {tone}")>{status_now.clone()}</span>
                                                            <span class="cmd-pill">{price_str}</span>
                                                        </div>
                                                        <div class="muted mono cloud-fleet-meta">
                                                            {format!(
                                                                "{} · agent {} · origin {} · {} · watchdog {}",
                                                                c.kind,
                                                                c.agent_name.clone().unwrap_or_else(|| "auto".to_owned()),
                                                                origin_reg,
                                                                c.run_id.clone().unwrap_or_else(|| "no active run".to_owned()),
                                                                watchdog_str
                                                            )}
                                                        </div>
                                                    </div>
                                                    <div class="cloud-inline">
                                                        {can_deploy.then(|| {
                                                            let cid = cid_dep.clone();
                                                            let ckind = ckind_dep.clone();
                                                            view! {
                                                                <button class="action-button primary" on:click=move |_| {
                                                                    let proj = session.selected_project.get_untracked();
                                                                    let base = session.api_base.get_untracked();
                                                                    let cid = cid.clone();
                                                                    let req = CloudDeployRequest {
                                                                        watchdog_hours: if ckind == "hosted" { None } else { Some(4) },
                                                                    };
                                                                    spawn_local(async move {
                                                                        match api_post::<CloudDeployRequest, serde_json::Value>(
                                                                            &base,
                                                                            &format!("/v1/projects/{proj}/clouds/{cid}/deploy"),
                                                                            &req,
                                                                        ).await {
                                                                            Ok(_) => {
                                                                                set_action_notice.set(Some(("Deploy queued on orchestrator.".to_owned(), false)));
                                                                                load_project_resources(session, proj).await;
                                                                            }
                                                                            Err(e) => set_action_notice.set(Some((e, true))),
                                                                        }
                                                                    });
                                                                }>"Deploy"</button>
                                                            }
                                                        })}
                                                        {can_edit.then(|| {
                                                            let ce = c_edit.clone();
                                                            view! {
                                                                <button class="action-button" on:click=move |_| {
                                                                    set_editing_cloud_id.set(Some(ce.id.clone()));
                                                                    set_cloud_name.set(ce.name.clone());
                                                                    set_cloud_kind.set(ce.kind.clone());
                                                                    set_design_topo.set(ce.topology.clone());
                                                                    set_selected_recipe.set(None);
                                                                    set_action_notice.set(Some((
                                                                        format!("Loaded '{}' into Deployment Designer above.", ce.name),
                                                                        false,
                                                                    )));
                                                                }>"Edit Design"</button>
                                                            }
                                                        })}
                                                        <button class="action-button" on:click=move |_| {
                                                            set_editing_cloud_id.set(None);
                                                            set_cloud_name.set(sanitize_cloud_name(&format!("{}-copy", c_clone.name)));
                                                            set_cloud_kind.set(c_clone.kind.clone());
                                                            set_design_topo.set(c_clone.topology.clone());
                                                            set_selected_recipe.set(None);
                                                            set_action_notice.set(Some((
                                                                format!("Cloned '{}' into Deployment Designer above.", c_clone.name),
                                                                false,
                                                            )));
                                                        }>"Clone"</button>
                                                        {can_teardown.then(|| {
                                                            let cid = cid_td.clone();
                                                            let cname = cname_td.clone();
                                                            view! {
                                                                <button class="action-button danger" on:click=move |_| {
                                                                    if teardown_confirm.get_untracked() != cname {
                                                                        set_teardown_confirm.set(cname.clone());
                                                                        set_action_notice.set(Some((
                                                                            format!("Click Tear Down again to confirm deleting Linodes for '{}' (orchestrator stays up).", cname),
                                                                            true,
                                                                        )));
                                                                        return;
                                                                    }
                                                                    set_teardown_confirm.set(String::new());
                                                                    let proj = session.selected_project.get_untracked();
                                                                    let base = session.api_base.get_untracked();
                                                                    let cid = cid.clone();
                                                                    let req = CloudTeardownRequest { confirm: cname.clone() };
                                                                    let cname_msg = cname.clone();
                                                                    spawn_local(async move {
                                                                        match api_post::<CloudTeardownRequest, serde_json::Value>(
                                                                            &base,
                                                                            &format!("/v1/projects/{proj}/clouds/{cid}/teardown"),
                                                                            &req,
                                                                        ).await {
                                                                            Ok(_) => {
                                                                                set_action_notice.set(Some((format!("Teardown queued for '{}'", cname_msg), false)));
                                                                                load_project_resources(session, proj).await;
                                                                            }
                                                                            Err(e) => set_action_notice.set(Some((e, true))),
                                                                        }
                                                                    });
                                                                }>"Tear Down"</button>
                                                            }
                                                        })}
                                                        {can_delete.then(|| {
                                                            let cid = cid_del.clone();
                                                            let cname = cname_del.clone();
                                                            view! {
                                                                <button class="action-button danger" on:click=move |_| {
                                                                    if delete_confirm.get_untracked() != cid {
                                                                        set_delete_confirm.set(cid.clone());
                                                                        set_action_notice.set(Some((
                                                                            format!("Click Delete again to remove draft/down cloud '{}'.", cname),
                                                                            true,
                                                                        )));
                                                                        return;
                                                                    }
                                                                    set_delete_confirm.set(String::new());
                                                                    let proj = session.selected_project.get_untracked();
                                                                    let base = session.api_base.get_untracked();
                                                                    let cid = cid.clone();
                                                                    let cname_msg = cname.clone();
                                                                    spawn_local(async move {
                                                                        match api_delete(&base, &format!("/v1/projects/{proj}/clouds/{cid}")).await {
                                                                            Ok(_) => {
                                                                                set_action_notice.set(Some((format!("Deleted cloud '{}'", cname_msg), false)));
                                                                                load_project_resources(session, proj).await;
                                                                            }
                                                                            Err(e) => set_action_notice.set(Some((e, true))),
                                                                        }
                                                                    });
                                                                }>"Delete"</button>
                                                            }
                                                        })}
                                                    </div>
                                                </div>

                                                <div class="region-power-strip">
                                                    {regions.into_iter().map(|r| {
                                                        let is_origin = r.region == origin_reg;
                                                        let is_paused = r.paused || paused.iter().any(|p| p == &r.region);
                                                        let city = region_short_city(&r.region);
                                                        let reg_id_wake = r.region.clone();
                                                        let reg_id_sleep = r.region.clone();
                                                        let reg_id_inc = r.region.clone();
                                                        let reg_id_dec = r.region.clone();
                                                        let cid_p = c.id.clone();
                                                        let cid_s1 = c.id.clone();
                                                        let cid_s2 = c.id.clone();
                                                        let edges_now = r.edges_min;
                                                        let edges_max = r.edges_max;

                                                        view! {
                                                            <div class=if is_paused { "region-power-chip paused" } else { "region-power-chip" }>
                                                                <div>
                                                                    <strong>{city}</strong>
                                                                    <span class="mono muted">
                                                                        {format!(
                                                                            " · {} · {}f/{}–{}e{}",
                                                                            r.region,
                                                                            r.forwarders,
                                                                            r.edges_min,
                                                                            r.edges_max,
                                                                            if r.transcode { " · VPU" } else { "" }
                                                                        )}
                                                                    </span>
                                                                </div>
                                                                <div class="cloud-inline">
                                                                    {(is_running && !is_paused).then(|| {
                                                                        let cid_dec = cid_s1.clone();
                                                                        let cid_inc = cid_s2.clone();
                                                                        let reg_dec = reg_id_dec.clone();
                                                                        let reg_inc = reg_id_inc.clone();
                                                                        let dec_disabled = edges_now <= 1;
                                                                        let inc_disabled = edges_now >= edges_max.max(16);
                                                                        view! {
                                                                            <button
                                                                                type="button"
                                                                                class="micro-scale-btn"
                                                                                disabled=dec_disabled
                                                                                title="Scale down 1 edge"
                                                                                on:click=move |_| {
                                                                                    let proj = session.selected_project.get_untracked();
                                                                                    let base = session.api_base.get_untracked();
                                                                                    let cid = cid_dec.clone();
                                                                                    let target = edges_now.saturating_sub(1).max(1);
                                                                                    let reg = reg_dec.clone();
                                                                                    let req = CloudScaleRequest { region: reg.clone(), edges: target };
                                                                                    spawn_local(async move {
                                                                                        match api_post::<CloudScaleRequest, serde_json::Value>(
                                                                                            &base,
                                                                                            &format!("/v1/projects/{proj}/clouds/{cid}/scale"),
                                                                                            &req,
                                                                                        ).await {
                                                                                            Ok(_) => {
                                                                                                set_action_notice.set(Some((format!("Queued scale {reg} → {target} edge(s)."), false)));
                                                                                                load_project_resources(session, proj).await;
                                                                                            }
                                                                                            Err(e) => set_action_notice.set(Some((e, true))),
                                                                                        }
                                                                                    });
                                                                                }
                                                                            >"−1e"</button>
                                                                            <button
                                                                                type="button"
                                                                                class="micro-scale-btn"
                                                                                disabled=inc_disabled
                                                                                title="Scale up 1 edge"
                                                                                on:click=move |_| {
                                                                                    let proj = session.selected_project.get_untracked();
                                                                                    let base = session.api_base.get_untracked();
                                                                                    let cid = cid_inc.clone();
                                                                                    let target = (edges_now + 1).min(edges_max.max(edges_now + 1)).min(16);
                                                                                    let reg = reg_inc.clone();
                                                                                    let req = CloudScaleRequest { region: reg.clone(), edges: target };
                                                                                    spawn_local(async move {
                                                                                        match api_post::<CloudScaleRequest, serde_json::Value>(
                                                                                            &base,
                                                                                            &format!("/v1/projects/{proj}/clouds/{cid}/scale"),
                                                                                            &req,
                                                                                        ).await {
                                                                                            Ok(_) => {
                                                                                                set_action_notice.set(Some((format!("Queued scale {reg} → {target} edge(s)."), false)));
                                                                                                load_project_resources(session, proj).await;
                                                                                            }
                                                                                            Err(e) => set_action_notice.set(Some((e, true))),
                                                                                        }
                                                                                    });
                                                                                }
                                                                            >"+1e"</button>
                                                                        }
                                                                    })}
                                                                    {if is_origin {
                                                                        view! { <span class="status-pill ok">"Origin"</span> }.into_any()
                                                                    } else if is_paused {
                                                                        let cid = cid_p.clone();
                                                                        view! {
                                                                            <button
                                                                                type="button"
                                                                                class="action-button primary"
                                                                                disabled=!is_running
                                                                                on:click=move |_| trigger_region_power(cid.clone(), reg_id_wake.clone(), true)
                                                                            >"Wake"</button>
                                                                        }.into_any()
                                                                    } else if is_running {
                                                                        let cid = cid_p.clone();
                                                                        view! {
                                                                            <button
                                                                                type="button"
                                                                                class="action-button"
                                                                                on:click=move |_| trigger_region_power(cid.clone(), reg_id_sleep.clone(), false)
                                                                            >"Sleep"</button>
                                                                        }.into_any()
                                                                    } else {
                                                                        view! { <span class="status-pill muted">"Standby"</span> }.into_any()
                                                                    }}
                                                                </div>
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>

                                                {(!addable.is_empty() && (is_running || can_edit)).then(|| {
                                                    let addable_opts = addable.clone();
                                                    let addable_ids: Vec<String> = addable.iter().map(|(id, _)| (*id).to_owned()).collect();
                                                    let cid_btn = cid_launch.clone();
                                                    let def_id = default_add_id.clone();
                                                    let c_stop_btn = c_add_stopped.clone();
                                                    view! {
                                                        <div class="region-launcher-bar">
                                                            <div class="cloud-inline">
                                                                <span class="origin-filter-label">
                                                                    {if is_running { "LAUNCH REGION" } else { "ADD REGION" }}
                                                                </span>
                                                                <select
                                                                    class="cloud-input compact"
                                                                    prop:value=move || {
                                                                        let cur = launch_pick.get();
                                                                        if addable_ids.iter().any(|x| x == &cur) {
                                                                            cur
                                                                        } else {
                                                                            def_id.clone()
                                                                        }
                                                                    }
                                                                    on:change=move |ev| set_launch_pick.set(event_target_value(&ev))
                                                                >
                                                                    {addable_opts.into_iter().map(|(id, label)| view! {
                                                                        <option value=id>{format!("{label} ({id})")}</option>
                                                                    }).collect_view()}
                                                                </select>
                                                                <button
                                                                    type="button"
                                                                    class=if is_running { "action-button primary" } else { "action-button" }
                                                                    on:click=move |_| {
                                                                        let cur = launch_pick.get_untracked();
                                                                        let chosen = if addable.iter().any(|(id, _)| *id == cur) {
                                                                            cur
                                                                        } else {
                                                                            default_add_id.clone()
                                                                        };
                                                                        if is_running {
                                                                            trigger_region_power(cid_btn.clone(), chosen, true);
                                                                        } else {
                                                                            add_region_to_stopped_cloud(c_stop_btn.clone(), chosen);
                                                                        }
                                                                    }
                                                                >{if is_running { "Launch Region" } else { "+ Add PoP" }}</button>
                                                            </div>
                                                            <div class="designer-chip-row">
                                                                {quick_addable.into_iter().map(|(qid, _)| {
                                                                    let city = region_short_city(qid);
                                                                    let qid_s = qid.to_owned();
                                                                    let cid_q = cid_launch.clone();
                                                                    let c_stop_q = c_add_stopped.clone();
                                                                    view! {
                                                                        <button
                                                                            type="button"
                                                                            class="designer-region-chip"
                                                                            on:click=move |_| {
                                                                                if is_running {
                                                                                    trigger_region_power(cid_q.clone(), qid_s.clone(), true);
                                                                                } else {
                                                                                    add_region_to_stopped_cloud(c_stop_q.clone(), qid_s.clone());
                                                                                }
                                                                            }
                                                                        >{format!("+ {city}")}</button>
                                                                    }
                                                                }).collect_view()}
                                                            </div>
                                                        </div>
                                                    }
                                                })}
                                            </article>
                                        }
                                    }).collect_view()}
                                </div>
                            }.into_any()
                        }}
                    </section>

                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Orchestrator Jobs"</h2>
                                <p class="panel-sub">"Live progress for deploys, region launches, scaling, and teardowns (auto-refreshes while active)."</p>
                            </div>
                        </div>
                        {move || {
                            let jobs = session.jobs.get();
                            if jobs.is_empty() {
                                return view! { <p class="muted">"No orchestrator jobs recorded for this project yet."</p> }.into_any();
                            }
                            view! {
                                <div class="table-wrap">
                                    <table class="data-table">
                                        <thead>
                                            <tr>
                                                <th>"Job"</th>
                                                <th>"Cloud"</th>
                                                <th>"Status"</th>
                                                <th>"Progress / Detail"</th>
                                                <th>"Action"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {jobs.into_iter().map(|j| {
                                                let tone = job_status_tone(&j.status);
                                                let pct = j.progress.as_ref().and_then(|p| p.pct).unwrap_or(if j.status == "succeeded" { 100 } else { 0 });
                                                let detail = if let Some(err) = j.error.clone() {
                                                    err
                                                } else if let Some(p) = j.progress.as_ref() {
                                                    if p.step.is_empty() {
                                                        p.message.clone()
                                                    } else {
                                                        format!("[{}] {}", p.step, p.message)
                                                    }
                                                } else {
                                                    j.created_at.clone()
                                                };
                                                let cancellable = matches!(j.status.as_str(), "queued" | "claimed" | "running");
                                                let jid = j.id.clone();
                                                let jcid = j.cloud_id.clone();

                                                view! {
                                                    <tr>
                                                        <td class="mono">
                                                            <strong>{j.kind.clone()}</strong>
                                                            <div class="muted">{j.id.clone()}</div>
                                                        </td>
                                                        <td class="mono">{j.cloud_name.unwrap_or_else(|| j.cloud_id.clone())}</td>
                                                        <td><span class=format!("status-pill {tone}")>{j.status.clone()}</span></td>
                                                        <td>
                                                            <div class="job-progress-wrap">
                                                                <div class="job-progress-bar">
                                                                    <div class=format!("job-progress-fill {tone}") style=format!("width:{pct}%")></div>
                                                                </div>
                                                                <span class="mono muted">{format!("{pct}% · {detail}")}</span>
                                                            </div>
                                                        </td>
                                                        <td>
                                                            {cancellable.then(|| {
                                                                let jid = jid.clone();
                                                                let jcid = jcid.clone();
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="action-button danger"
                                                                        on:click=move |_| {
                                                                            let proj = session.selected_project.get_untracked();
                                                                            let base = session.api_base.get_untracked();
                                                                            let jid = jid.clone();
                                                                            let jcid = jcid.clone();
                                                                            spawn_local(async move {
                                                                                match api_post_empty(
                                                                                    &base,
                                                                                    &format!("/v1/projects/{proj}/clouds/{jcid}/jobs/{jid}/cancel"),
                                                                                ).await {
                                                                                    Ok(_) => {
                                                                                        set_action_notice.set(Some((format!("Requested cancel for {jid}."), false)));
                                                                                        load_project_resources(session, proj).await;
                                                                                    }
                                                                                    Err(e) => set_action_notice.set(Some((e, true))),
                                                                                }
                                                                            });
                                                                        }
                                                                    >"Cancel"</button>
                                                                }
                                                            })}
                                                        </td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }}
                    </section>
                }.into_any()
            }}
        </div>
    }
}

// ── API Keys & Access Page (#keys) ───────────────────────────────────────────

fn copy_to_clipboard(text: &str) {
    let Some(w) = web_sys::window() else {
        return;
    };
    let Ok(nav) = js_sys::Reflect::get(&w, &JsValue::from_str("navigator")) else {
        return;
    };
    let Ok(clip) = js_sys::Reflect::get(&nav, &JsValue::from_str("clipboard")) else {
        return;
    };
    if let Ok(write_fn) = js_sys::Reflect::get(&clip, &JsValue::from_str("writeText")) {
        if let Some(f) = write_fn.dyn_ref::<js_sys::Function>() {
            let _ = f.call1(&clip, &JsValue::from_str(text));
        }
    }
}

#[component]
pub fn KeysPage(session: CloudSession) -> impl IntoView {
    let (key_name, set_key_name) = signal(String::new());
    let (minted_secret, set_minted_secret) = signal(None::<(String, String)>);
    let (notice, set_notice) = signal(None::<(String, bool)>);

    let (cli_tokens, set_cli_tokens) = signal(Vec::<CliTokenItem>::new());
    let (pat_name, set_pat_name) = signal(String::new());
    let (pat_ttl, set_pat_ttl) = signal(30_u32);
    let (minted_pat, set_minted_pat) = signal(None::<CliTokenCreateResponse>);
    let (pat_notice, set_pat_notice) = signal(None::<(String, bool)>);

    let reload_cli_tokens = move || {
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            if let Ok(list) = api_get::<ListEnvelope<CliTokenItem>>(&base, "/v1/cli/tokens").await {
                set_cli_tokens.set(list.items);
            }
        });
    };

    Effect::new(move |_| {
        if session.me.get().is_some() {
            reload_cli_tokens();
        }
    });

    let create_pat = move |_| {
        let name = pat_name.get_untracked().trim().to_owned();
        let name = if name.is_empty() {
            "cli-automation".to_owned()
        } else {
            name
        };
        let ttl_days = pat_ttl.get_untracked().clamp(1, 365);
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = CliTokenCreateRequest {
                name,
                ttl_days: Some(ttl_days),
            };
            match api_post::<CliTokenCreateRequest, CliTokenCreateResponse>(
                &base,
                "/v1/cli/tokens",
                &req,
            )
            .await
            {
                Ok(created) => {
                    set_pat_name.set(String::new());
                    set_pat_notice.set(Some((
                        format!(
                            "Created personal token {} ({}) — copy it now (shown once).",
                            created.name, created.id
                        ),
                        false,
                    )));
                    set_minted_pat.set(Some(created));
                    reload_cli_tokens();
                }
                Err(e) => set_pat_notice.set(Some((e, true))),
            }
        });
    };

    let create_key = move |_| {
        let proj = session.selected_project.get_untracked();
        let name = key_name.get_untracked().trim().to_owned();
        if proj.is_empty() || name.is_empty() {
            set_notice.set(Some(("Select a project and enter a key name.".to_owned(), true)));
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = ApiKeyCreateRequest { name };
            match api_post::<ApiKeyCreateRequest, ApiKeyCreateResponse>(
                &base,
                &format!("/v1/projects/{proj}/keys"),
                &req,
            )
            .await
            {
                Ok(created) => {
                    set_key_name.set(String::new());
                    set_minted_secret.set(Some((created.key.id.clone(), created.secret)));
                    set_notice.set(Some((
                        format!("Created API key {} — copy the secret now (shown once).", created.key.id),
                        false,
                    )));
                    load_project_resources(session, proj).await;
                }
                Err(e) => set_notice.set(Some((e, true))),
            }
        });
    };

    view! {
        <div class="cloud-page">
            {move || {
                if session.me.get().is_none() {
                    return view! {
                        <section class="panel cloud-panel">
                            <div class="panel-head">
                                <div>
                                    <h2>"Sign in to manage API keys"</h2>
                                    <p class="panel-sub">"API keys sign NTL1 edge playback/ingest tickets and SDK requests."</p>
                                </div>
                                <a class="action-button" href="#account">"Open Account & Sign In"</a>
                            </div>
                        </section>
                    }.into_any();
                }

                view! {
                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Personal Access Tokens (CLI & Automation)"</h2>
                                <p class="panel-sub">"User-scoped wvp_... tokens for wavey CLI, CI/CD, and orchestrating hosted or private Linode clouds."</p>
                            </div>
                            <button type="button" class="refresh-button" on:click=move |_| reload_cli_tokens()>"Reload"</button>
                        </div>
                        <div class="cloud-inline">
                            <input
                                class="cloud-input"
                                placeholder="e.g. macbook-cli or e2e-test"
                                prop:value=move || pat_name.get()
                                on:input=move |ev| set_pat_name.set(event_target_value(&ev))
                            />
                            <select
                                class="cloud-input compact"
                                prop:value=move || pat_ttl.get().to_string()
                                on:change=move |ev| {
                                    if let Ok(v) = event_target_value(&ev).parse::<u32>() {
                                        set_pat_ttl.set(v.clamp(1, 365));
                                    }
                                }
                            >
                                <option value="1">"1 day"</option>
                                <option value="7">"7 days"</option>
                                <option value="30">"30 days"</option>
                                <option value="90">"90 days"</option>
                                <option value="365">"1 year"</option>
                            </select>
                            <button type="button" class="action-button primary" on:click=create_pat>"Create Personal Token"</button>
                        </div>
                        {move || pat_notice.get().map(|(msg, err)| view! {
                            <div class=if err { "cloud-banner bad" } else { "cloud-banner ok" }>{msg}</div>
                        })}
                        {move || minted_pat.get().map(|created| {
                            let tok_copy = created.token.clone();
                            let save_cmd = format!(
                                "mkdir -p ~/.config/wavey && printf '%s\\n' '{}' > ~/.config/wavey/test-token && chmod 600 ~/.config/wavey/test-token",
                                created.token
                            );
                            let save_cmd_copy = save_cmd.clone();
                            view! {
                                <div class="cloud-secret-box">
                                    <div class="cloud-inline" style="justify-content: space-between; margin-bottom: 6px;">
                                        <strong>{format!("Personal Token: {} ({})", created.name, created.id)}</strong>
                                        <span class="mono muted">{format!("expires {}", created.expires_at)}</span>
                                    </div>
                                    <div class="cloud-inline" style="margin-bottom: 8px;">
                                        <code class="mono" style="word-break: break-all;">{created.token.clone()}</code>
                                        <button
                                            type="button"
                                            class="action-button"
                                            on:click=move |_| {
                                                copy_to_clipboard(&tok_copy);
                                                set_pat_notice.set(Some(("Copied personal token to clipboard.".to_owned(), false)));
                                            }
                                        >"Copy Token"</button>
                                    </div>
                                    <div class="cloud-inline">
                                        <code class="mono muted" style="font-size: 11px; word-break: break-all;">{save_cmd}</code>
                                        <button
                                            type="button"
                                            class="action-button"
                                            on:click=move |_| {
                                                copy_to_clipboard(&save_cmd_copy);
                                                set_pat_notice.set(Some(("Copied save command to clipboard.".to_owned(), false)));
                                            }
                                        >"Copy Command"</button>
                                    </div>
                                </div>
                            }
                        })}
                        {move || {
                            let list = cli_tokens.get();
                            if list.is_empty() {
                                return view! { <p class="muted" style="margin-top: 10px;">"No personal CLI tokens created yet."</p> }.into_any();
                            }
                            view! {
                                <div class="table-wrap" style="margin-top: 12px;">
                                    <table class="data-table">
                                        <thead>
                                            <tr>
                                                <th>"Token ID"</th>
                                                <th>"Name"</th>
                                                <th>"Status"</th>
                                                <th>"Expires"</th>
                                                <th>"Last Used"</th>
                                                <th>"Action"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {list.into_iter().map(|t| {
                                                let revoked = t.revoked_at.is_some();
                                                let tid = t.id.clone();
                                                let tname = t.name.clone();
                                                view! {
                                                    <tr>
                                                        <td class="mono">{t.id.clone()}</td>
                                                        <td>{t.name.clone()}</td>
                                                        <td>
                                                            <span class=if revoked { "status-pill muted" } else { "status-pill ok" }>
                                                                {if revoked { "revoked" } else { "active" }}
                                                            </span>
                                                        </td>
                                                        <td class="mono">{t.expires_at.clone()}</td>
                                                        <td class="mono muted">{t.last_used_at.unwrap_or_else(|| "never".to_owned())}</td>
                                                        <td>
                                                            {(!revoked).then(|| {
                                                                let tid = tid.clone();
                                                                let tname = tname.clone();
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="action-button danger"
                                                                        on:click=move |_| {
                                                                            let base = session.api_base.get_untracked();
                                                                            let tid = tid.clone();
                                                                            let tname = tname.clone();
                                                                            spawn_local(async move {
                                                                                match api_delete(&base, &format!("/v1/cli/tokens/{tid}")).await {
                                                                                    Ok(()) => {
                                                                                        set_pat_notice.set(Some((format!("Revoked personal token '{tname}' ({tid})."), false)));
                                                                                        reload_cli_tokens();
                                                                                    }
                                                                                    Err(e) => set_pat_notice.set(Some((e, true))),
                                                                                }
                                                                            });
                                                                        }
                                                                    >"Revoke"</button>
                                                                }
                                                            })}
                                                        </td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }}
                    </section>

                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Mint Project API Key"</h2>
                                <p class="panel-sub">"Used by server SDKs and publishers to mint short-lived NTL1 edge auth tickets."</p>
                            </div>
                        </div>
                        <div class="cloud-inline">
                            <input
                                class="cloud-input"
                                placeholder="e.g. production-ingest"
                                prop:value=move || key_name.get()
                                on:input=move |ev| set_key_name.set(event_target_value(&ev))
                            />
                            <button class="action-button primary" on:click=create_key>"Create Key"</button>
                        </div>
                        {move || notice.get().map(|(msg, err)| view! {
                            <div class=if err { "cloud-banner bad" } else { "cloud-banner ok" }>{msg}</div>
                        })}
                        {move || minted_secret.get().map(|(id, secret)| view! {
                            <div class="cloud-secret-box">
                                <div><strong>{format!("Key ID: {id}")}</strong></div>
                                <code class="mono">{secret}</code>
                            </div>
                        })}
                    </section>

                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Active & Revoked API Keys"</h2>
                                <p class="panel-sub">"Revoking a key propagates to all edges within 1 second via /auth-snapshot."</p>
                            </div>
                        </div>
                        {move || {
                            let list = session.keys.get();
                            if list.is_empty() {
                                return view! { <p class="muted">"No API keys in this project yet."</p> }.into_any();
                            }
                            view! {
                                <div class="table-wrap">
                                    <table class="data-table">
                                        <thead>
                                            <tr>
                                                <th>"Key ID"</th>
                                                <th>"Name"</th>
                                                <th>"Status"</th>
                                                <th>"Created"</th>
                                                <th>"Action"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {list.into_iter().map(|k| {
                                                let revoked = k.revoked_at.is_some();
                                                let kid = k.id.clone();
                                                view! {
                                                    <tr>
                                                        <td class="mono">{k.id.clone()}</td>
                                                        <td>{k.name.clone()}</td>
                                                        <td>
                                                            <span class=if revoked { "status-pill muted" } else { "status-pill ok" }>
                                                                {if revoked { "revoked" } else { "active" }}
                                                            </span>
                                                        </td>
                                                        <td class="mono">{k.created_at.clone()}</td>
                                                        <td>
                                                            {(!revoked).then(|| {
                                                                let kid = kid.clone();
                                                                view! {
                                                                    <button class="action-button danger" on:click=move |_| {
                                                                        let proj = session.selected_project.get_untracked();
                                                                        let base = session.api_base.get_untracked();
                                                                        let kid = kid.clone();
                                                                        spawn_local(async move {
                                                                            match api_delete(&base, &format!("/v1/projects/{proj}/keys/{kid}")).await {
                                                                                Ok(()) => {
                                                                                    set_notice.set(Some((format!("Revoked key {kid}"), false)));
                                                                                    load_project_resources(session, proj).await;
                                                                                }
                                                                                Err(e) => set_notice.set(Some((e, true))),
                                                                            }
                                                                        });
                                                                    }>"Revoke"</button>
                                                                }
                                                            })}
                                                        </td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }}
                    </section>
                }.into_any()
            }}
        </div>
    }
}

// ── Account, Zeroth Auth & Billing Page (#account) ───────────────────────────

#[component]
pub fn AccountPage(session: CloudSession) -> impl IntoView {
    let (email, set_email) = signal(String::new());
    let (password, set_password) = signal(String::new());
    let (magic_code, set_magic_code) = signal(String::new());
    let (magic_sent, set_magic_sent) = signal(false);
    let (auth_msg, set_auth_msg) = signal(None::<(String, bool)>);
    let (checkout_plan, set_checkout_plan) = signal("pro".to_owned());

    let request_magic = move |_| {
        let addr = email.get_untracked().trim().to_owned();
        if addr.is_empty() {
            set_auth_msg.set(Some(("Enter your email address.".to_owned(), true)));
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = MagicLinkRequestBody { email: addr };
            match api_post::<MagicLinkRequestBody, MagicLinkRequestResponse>(
                &base,
                "/v1/auth/magic/request",
                &req,
            )
            .await
            {
                Ok(resp) => {
                    set_magic_sent.set(true);
                    set_auth_msg.set(Some((
                        format!(
                            "Wavey ID magic link & 6-digit code sent (expires in {}s).",
                            resp.expires_in_seconds
                        ),
                        false,
                    )));
                }
                Err(e) => set_auth_msg.set(Some((e, true))),
            }
        });
    };

    let verify_magic = move |_| {
        let code = magic_code.get_untracked().trim().to_owned();
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = MagicLinkPollBody {
                code: if code.is_empty() { None } else { Some(code) },
            };
            match api_post::<MagicLinkPollBody, MagicLinkPollResponse>(
                &base,
                "/v1/auth/magic/poll",
                &req,
            )
            .await
            {
                Ok(resp) if resp.status == "complete" => {
                    set_magic_sent.set(false);
                    set_magic_code.set(String::new());
                    set_auth_msg.set(Some(("Signed in via Wavey ID (Zeroth).".to_owned(), false)));
                    refresh_cloud_session(session);
                }
                Ok(resp) => {
                    let msg = resp
                        .message
                        .unwrap_or_else(|| format!("Status: {}", resp.status));
                    set_auth_msg.set(Some((msg, resp.status != "pending")));
                }
                Err(e) => set_auth_msg.set(Some((e, true))),
            }
        });
    };

    let password_login = move |_| {
        let addr = email.get_untracked().trim().to_owned();
        let pw = password.get_untracked();
        if addr.is_empty() || pw.is_empty() {
            set_auth_msg.set(Some(("Enter email and password.".to_owned(), true)));
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = LoginRequest {
                email: addr,
                password: pw,
            };
            match api_post::<LoginRequest, MeResponse>(&base, "/v1/auth/login", &req).await {
                Ok(_) => {
                    set_password.set(String::new());
                    set_auth_msg.set(Some(("Signed in.".to_owned(), false)));
                    refresh_cloud_session(session);
                }
                Err(e) => set_auth_msg.set(Some((e, true))),
            }
        });
    };

    let sign_out = move |_| {
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let _ = api_post_empty(&base, "/v1/auth/logout").await;
            set_auth_msg.set(Some(("Signed out.".to_owned(), false)));
            refresh_cloud_session(session);
        });
    };

    let open_checkout = move |_| {
        let base = session.api_base.get_untracked();
        let plan = checkout_plan.get_untracked();
        let org_id = session
            .billing
            .get_untracked()
            .map(|b| b.org_id);
        spawn_local(async move {
            let req = BillingCheckoutRequest {
                plan_id: plan,
                org_id,
            };
            match api_post::<BillingCheckoutRequest, BillingCheckoutResponse>(
                &base,
                "/v1/billing/checkout",
                &req,
            )
            .await
            {
                Ok(resp) => {
                    if let Some(w) = web_sys::window() {
                        let _ = w.location().set_href(&resp.url);
                    }
                }
                Err(e) => set_auth_msg.set(Some((e, true))),
            }
        });
    };

    let open_portal = move |_| {
        let base = session.api_base.get_untracked();
        let org_id = session.billing.get_untracked().map(|b| b.org_id);
        spawn_local(async move {
            let req = BillingPortalRequest { org_id };
            match api_post::<BillingPortalRequest, BillingPortalResponse>(
                &base,
                "/v1/billing/portal",
                &req,
            )
            .await
            {
                Ok(resp) => {
                    if let Some(w) = web_sys::window() {
                        let _ = w.location().set_href(&resp.url);
                    }
                }
                Err(e) => set_auth_msg.set(Some((e, true))),
            }
        });
    };

    let show_debug_endpoint = session.surface != AppSurface::CustomerApp
        || query_param("debug").as_deref() == Some("1");

    view! {
        <div class="cloud-page">
            {show_debug_endpoint.then(|| view! {
                <section class="panel cloud-panel">
                    <div class="panel-head">
                        <div>
                            <h2>"Control API Endpoint"</h2>
                            <p class="panel-sub">"Leave blank for same-origin /v1/* (recommended when hosted behind the orchestration Linode Caddy proxy)."</p>
                        </div>
                    </div>
                    <div class="cloud-inline">
                        <input
                            class="cloud-input"
                            placeholder="Same-origin (/v1/*) or https://wavey.io"
                            prop:value=move || session.api_base.get()
                            on:input=move |ev| session.set_api_base.set(event_target_value(&ev))
                        />
                        <button class="action-button" on:click=move |_| refresh_cloud_session(session)>"Reconnect"</button>
                    </div>
                    <div class="cloud-form-grid" style="margin-top: 10px;">
                        <label class="cloud-field">
                            <span>"Customer App URL (for dashboard switcher)"</span>
                            <div class="cloud-inline">
                                <input
                                    class="cloud-input"
                                    placeholder="https://wavey.io/app"
                                    prop:value=move || session.cloud_ui_base.get()
                                    on:input=move |ev| session.set_cloud_ui_base.set(event_target_value(&ev))
                                />
                                <a
                                    class="action-button"
                                    href=move || cloud_ui_url_for_slug(&session.cloud_ui_base.get(), "account")
                                >
                                    "Open Wavey App ↗"
                                </a>
                            </div>
                        </label>
                    </div>
                </section>
            })}
            {move || session.status_error.get().map(|err| view! {
                <div class="cloud-banner bad">{err}</div>
            })}
            {move || auth_msg.get().map(|(msg, err)| view! {
                <div class=if err { "cloud-banner bad" } else { "cloud-banner ok" }>{msg}</div>
            })}

            {move || match session.me.get() {
                None => view! {
                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Sign in with Wavey ID (Zeroth)"</h2>
                                <p class="panel-sub">"Passwordless magic link + 6-digit code via id.wavey.io, or local account password."</p>
                            </div>
                        </div>
                        <div class="cloud-form-grid">
                            <label class="cloud-field">
                                <span>"Email"</span>
                                <input
                                    class="cloud-input"
                                    type="email"
                                    placeholder="you@studio.com"
                                    prop:value=move || email.get()
                                    on:input=move |ev| set_email.set(event_target_value(&ev))
                                />
                            </label>
                            <div class="cloud-field">
                                <span>"Wavey ID (Zeroth)"</span>
                                <button class="action-button primary" on:click=request_magic>"Send Magic Link / Code"</button>
                            </div>
                        </div>

                        {move || magic_sent.get().then(|| view! {
                            <div class="cloud-inline" style="margin-top: 12px;">
                                <input
                                    class="cloud-input"
                                    placeholder="6-digit verification code"
                                    prop:value=move || magic_code.get()
                                    on:input=move |ev| set_magic_code.set(event_target_value(&ev))
                                />
                                <button class="action-button primary" on:click=verify_magic>"Verify Code"</button>
                            </div>
                        })}

                        <div class="cloud-divider"></div>
                        <div class="cloud-form-grid">
                            <label class="cloud-field">
                                <span>"Password (fallback)"</span>
                                <input
                                    class="cloud-input"
                                    type="password"
                                    placeholder="••••••••••••"
                                    prop:value=move || password.get()
                                    on:input=move |ev| set_password.set(event_target_value(&ev))
                                />
                            </label>
                            <div class="cloud-field">
                                <span>"Email / password login"</span>
                                <button class="action-button" on:click=password_login>"Sign In"</button>
                            </div>
                        </div>
                    </section>
                }.into_any(),
                Some(me) => {
                    let orgs = me.orgs.clone();
                    view! {
                        <section class="panel cloud-panel">
                            <div class="panel-head">
                                <div>
                                    <h2>{me.user.email.clone()}</h2>
                                    <p class="panel-sub">
                                        {format!(
                                            "{} · {}",
                                            me.user.name.unwrap_or_else(|| "Operator".to_owned()),
                                            if me.user.is_admin { "Wavey Staff" } else { "Customer Account" }
                                        )}
                                    </p>
                                </div>
                                <button class="action-button danger" on:click=sign_out>"Sign Out"</button>
                            </div>
                            <div class="agent-strip">
                                {orgs.into_iter().map(|m| view! {
                                    <span class="status-pill ok">
                                        {format!("{} ({}) · role: {} · plan: {}", m.org.name, m.org.slug, m.role, m.org.plan)}
                                    </span>
                                }).collect_view()}
                            </div>
                        </section>

                        <section class="panel cloud-panel">
                            <div class="panel-head">
                                <div>
                                    <h2>"Billing, Quotas & Edge Auth Gate"</h2>
                                    <p class="panel-sub">"Stripe subscription status, monthly egress ceiling, and live NTL1 grant_epoch revocation counter."</p>
                                </div>
                            </div>
                            {move || match session.billing.get() {
                                None => view! { <p class="muted">"Loading billing status…"</p> }.into_any(),
                                Some(b) => {
                                    let tone = if b.suspended { "bad" } else { "ok" };
                                    let cap = b.max_egress_gb_per_month.map(|g| format!("{g} GB/mo")).unwrap_or_else(|| "unmetered".to_owned());
                                    let invoices = b.recent_invoices.clone();
                                    view! {
                                        <div class="agent-strip" style="margin-bottom: 14px;">
                                            <span class=format!("status-pill {tone}")>{if b.suspended { "SUSPENDED" } else { "ACTIVE" }}</span>
                                            <span class="cmd-pill">{format!("Plan: {}", b.plan)}</span>
                                            <span class="cmd-pill">{format!("Egress cap: {cap}")}</span>
                                            <span class="cmd-pill">{format!("grant_epoch: {}", b.grant_epoch)}</span>
                                        </div>
                                        <div class="cloud-inline" style="margin-bottom: 14px;">
                                            <select
                                                class="cloud-input"
                                                prop:value=move || checkout_plan.get()
                                                on:change=move |ev| set_checkout_plan.set(event_target_value(&ev))
                                            >
                                                <option value="pro">"Pro Plan"</option>
                                                <option value="enterprise">"Enterprise Plan"</option>
                                            </select>
                                            <button class="action-button primary" on:click=open_checkout>"Upgrade via Stripe Checkout"</button>
                                            <button class="action-button" on:click=open_portal>"Manage Billing Portal"</button>
                                        </div>
                                        {(!invoices.is_empty()).then(|| view! {
                                            <div class="table-wrap">
                                                <table class="data-table">
                                                    <thead>
                                                        <tr>
                                                            <th>"Invoice"</th>
                                                            <th>"Amount"</th>
                                                            <th>"Status"</th>
                                                        </tr>
                                                    </thead>
                                                    <tbody>
                                                        {invoices.into_iter().map(|inv| view! {
                                                            <tr>
                                                                <td class="mono">{inv.stripe_invoice_id}</td>
                                                                <td class="mono">{format!("{:.2} {}", inv.amount_due_cents as f64 / 100.0, inv.currency.to_uppercase())}</td>
                                                                <td>{inv.status}</td>
                                                            </tr>
                                                        }).collect_view()}
                                                    </tbody>
                                                </table>
                                            </div>
                                        })}
                                    }.into_any()
                                }
                            }}
                        </section>
                    }.into_any()
                }
            }}
        </div>
    }
}

// ── Consolidated Ops: Cloud Overview, Region Power & Cloud Topology Map ──────

fn format_bps_compact(bps: f64) -> String {
    if !bps.is_finite() || bps <= 0.0 {
        return "0 bps".to_owned();
    }
    if bps >= 1_000_000_000.0 {
        format!("{:.2} Gbps", bps / 1_000_000_000.0)
    } else if bps >= 1_000_000.0 {
        format!("{:.1} Mbps", bps / 1_000_000.0)
    } else if bps >= 1_000.0 {
        format!("{:.0} kbps", bps / 1_000.0)
    } else {
        format!("{:.0} bps", bps)
    }
}

/// Shared interactive world-map container used across all Wavey Ops maps
/// (Overview/Network topology map and Cloud topology map).
/// Provides unified pan/zoom, `Escape` handling, and a Full Screen toggle.
#[component]
pub fn WorldMapViewport(
    #[prop(into)] label: String,
    #[prop(into)] aria_label: String,
    #[prop(optional, into)] extra_class: String,
    #[prop(default = true)] interactive: bool,
    #[prop(optional)] fullscreen: Option<(ReadSignal<bool>, WriteSignal<bool>)>,
    children: Children,
) -> impl IntoView {
    let (fs_read, fs_write) = fullscreen.unwrap_or_else(|| signal(false));
    let (map_zoom, set_map_zoom) = signal(1.0_f64);
    let (map_pan_x, set_map_pan_x) = signal(0.0_f64);
    let (map_pan_y, set_map_pan_y) = signal(0.0_f64);
    let (drag_start, set_drag_start) = signal(None::<(f64, f64, f64, f64)>);

    view! {
        <div
            class=move || {
                let mut cls = String::from("world-map");
                if !extra_class.is_empty() {
                    cls.push(' ');
                    cls.push_str(&extra_class);
                }
                if interactive && drag_start.get().is_some() {
                    cls.push_str(" dragging");
                }
                if fs_read.get() {
                    cls.push_str(" is-fullscreen");
                }
                cls
            }
            tabindex="0"
            aria-label=aria_label
            on:keydown=move |event| {
                if event.key() == "Escape" && fs_read.get() {
                    fs_write.set(false);
                }
            }
            on:pointerdown=move |event| {
                if !interactive {
                    return;
                }
                event.prevent_default();
                set_drag_start.set(Some((
                    event.client_x() as f64,
                    event.client_y() as f64,
                    map_pan_x.get(),
                    map_pan_y.get(),
                )));
            }
            on:pointermove=move |event| {
                if !interactive {
                    return;
                }
                if let Some((sx, sy, ox, oy)) = drag_start.get() {
                    set_map_pan_x.set(ox + event.client_x() as f64 - sx);
                    set_map_pan_y.set(oy + event.client_y() as f64 - sy);
                }
            }
            on:pointerup=move |_| set_drag_start.set(None)
            on:pointercancel=move |_| set_drag_start.set(None)
            on:pointerleave=move |_| set_drag_start.set(None)
            on:wheel=move |event| {
                if !interactive {
                    return;
                }
                event.prevent_default();
                let factor = (-event.delta_y() * 0.0015).exp();
                set_map_zoom.update(|v| *v = (*v * factor).clamp(1.0, 3.0));
            }
            on:dblclick=move |event| {
                if !interactive {
                    return;
                }
                event.prevent_default();
                set_map_zoom.update(|v| *v = (*v + 0.5).min(3.0));
            }
        >
            <div
                class="map-zoom-controls"
                aria-label="Map controls"
                on:pointerdown=move |event| event.stop_propagation()
            >
                {interactive.then(|| {
                    let lbl = label.clone();
                    view! {
                        <span>{lbl}</span>
                        <button type="button" class:active=move || (map_zoom.get() - 1.0).abs() < 0.01 on:click=move |e| { e.stop_propagation(); set_map_zoom.set(1.0); }>"100%"</button>
                        <button type="button" class:active=move || (map_zoom.get() - 1.5).abs() < 0.01 on:click=move |e| { e.stop_propagation(); set_map_zoom.set(1.5); }>"150%"</button>
                        <button type="button" class:active=move || (map_zoom.get() - 2.0).abs() < 0.01 on:click=move |e| { e.stop_propagation(); set_map_zoom.set(2.0); }>"200%"</button>
                        <button type="button" class="map-reset" on:click=move |e| { e.stop_propagation(); set_map_zoom.set(1.0); set_map_pan_x.set(0.0); set_map_pan_y.set(0.0); }>"RESET"</button>
                    }
                })}
                <button
                    type="button"
                    class="map-fullscreen-btn"
                    class:active=move || fs_read.get()
                    aria-pressed=move || fs_read.get()
                    aria-label=move || if fs_read.get() { "Exit full screen map" } else { "Enter full screen map" }
                    on:click=move |e| {
                        e.stop_propagation();
                        fs_write.update(|v| *v = !*v);
                    }
                >{move || if fs_read.get() { "EXIT FULL SCREEN" } else { "FULL SCREEN" }}</button>
                {interactive.then(|| view! {
                    <small>{move || if fs_read.get() {
                        format!("{:.0}% · ESC TO EXIT", map_zoom.get() * 100.0)
                    } else {
                        format!("{:.0}% · DRAG TO PAN · WHEEL TO ZOOM", map_zoom.get() * 100.0)
                    }}</small>
                })}
            </div>
            <div
                class="world-map-stage"
                style=move || {
                    if interactive {
                        format!("transform: translate3d({:.1}px, {:.1}px, 0) scale({:.3});", map_pan_x.get(), map_pan_y.get(), map_zoom.get())
                    } else {
                        String::new()
                    }
                }
            >
                <img src="/_mc/world-map.png" alt="" aria-hidden="true" />
                <div class="map-graticule" aria-hidden="true"></div>
                {children()}
            </div>
        </div>
    }
}

#[component]
pub fn CloudTopologyMap(session: CloudSession) -> impl IntoView {
    let (origin_filter, set_origin_filter) = signal("all".to_owned());

    let active_cloud = move || {
        let sel = session.selected_cloud.get();
        let list = session.clouds.get();
        list.iter()
            .find(|c| c.id == sel)
            .or_else(|| list.first())
            .cloned()
    };

    view! {
        {move || {
            let Some(cloud) = active_cloud() else {
                return view! { <></> }.into_any();
            };
            let origins = cloud_contributor_origins(&cloud.topology);
            let selected_origin = origin_filter.get();
            let active_origins: Vec<String> = if selected_origin == "all" {
                origins.clone()
            } else {
                origins
                    .iter()
                    .filter(|r| *r == &selected_origin)
                    .cloned()
                    .collect()
            };
            let paused = cloud.paused_regions.clone();
            let regions = cloud.topology.regions.clone();
            let map_label = cloud.name.to_uppercase();
            let map_aria = format!("Cloud topology map for {}", cloud.name);

            view! {
                <div class="origin-filter-bar" role="group" aria-label="Filter contributor origins">
                    <span class="origin-filter-label">"ORIGINS"</span>
                    <div class="filter-pills">
                        <button
                            type="button"
                            class=move || if origin_filter.get() == "all" { "filter-pill active" } else { "filter-pill" }
                            on:click=move |_| set_origin_filter.set("all".to_owned())
                        >{format!("All origins ({})", origins.len())}</button>
                        {origins.iter().map(|r| {
                            let reg_id = r.clone();
                            let reg_click = r.clone();
                            let reg_check = r.clone();
                            let city = region_coordinates(r)
                                .map(|(_, _, c)| c.to_owned())
                                .unwrap_or_else(|| reg_id.clone());
                            view! {
                                <button
                                    type="button"
                                    class=move || if origin_filter.get() == reg_check { "filter-pill active" } else { "filter-pill" }
                                    on:click=move |_| set_origin_filter.set(reg_click.clone())
                                >{format!("{city} ({reg_id})")}</button>
                            }
                        }).collect_view()}
                    </div>
                </div>
                <WorldMapViewport label=map_label aria_label=map_aria interactive=true>
                    <svg class="network-links" viewBox="0 0 1000 500" preserveAspectRatio="none" aria-hidden="true">
                        {active_origins.iter().enumerate().map(|(idx, origin_reg)| {
                            let origin_xy = region_coordinates(origin_reg)
                                .map(|(lat, lon, _)| project_region_percent(lat, lon));
                            let link_cls = if idx == 0 { "network-link primary" } else { "network-link warm" };
                            origin_xy.map(|(ox, oy)| {
                                regions.iter().filter_map(|r| {
                                    if &r.region == origin_reg || paused.iter().any(|p| p == &r.region) {
                                        return None;
                                    }
                                    let (lat, lon, _) = region_coordinates(&r.region)?;
                                    let (dx, dy) = project_region_percent(lat, lon);
                                    let x1 = ox * 10.0;
                                    let y1 = oy * 5.0;
                                    let x2 = dx * 10.0;
                                    let y2 = dy * 5.0;
                                    let mx = (x1 + x2) * 0.5;
                                    let arc_lift = ((x2 - x1).abs() * 0.14).min(65.0) + (idx as f64 * 12.0);
                                    let my = (y1 + y2) * 0.5 - arc_lift;
                                    let d = format!("M {x1:.1} {y1:.1} Q {mx:.1} {my:.1} {x2:.1} {y2:.1}");
                                    Some(view! { <path class=link_cls d=d /> })
                                }).collect_view()
                            })
                        }).collect_view()}
                    </svg>
                    {regions.into_iter().filter_map(|r| {
                        let (lat, lon, city) = region_coordinates(&r.region)?;
                        let (left, top) = project_region_percent(lat, lon);
                        let is_active_origin = active_origins.iter().any(|o| o == &r.region);
                        let is_any_origin = origins.iter().any(|o| o == &r.region);
                        let is_paused = paused.iter().any(|p| p == &r.region);
                        let tone = if is_paused { "warn" } else { "healthy" };
                        let label = if is_paused {
                            format!("{city} · sleeping")
                        } else if is_active_origin {
                            format!("{city} ◆ · {}f/{}e", r.forwarders, r.edges_min)
                        } else {
                            format!("{city} · {}f/{}e", r.forwarders, r.edges_min)
                        };
                        Some(view! {
                            <div
                                class=format!(
                                    "map-node {tone} {}",
                                    if is_active_origin { "origin" } else if is_any_origin { "origin-dim" } else { "" }
                                )
                                style=format!("left:{left:.3}%;top:{top:.3}%")
                                title=format!(
                                    "{} ({}) · {}{} forwarders · {}-{} edges",
                                    city,
                                    r.region,
                                    if is_any_origin { "contributor origin · " } else { "" },
                                    r.forwarders,
                                    r.edges_min,
                                    r.edges_max
                                )
                            >
                                <i></i><span>{label}</span>
                            </div>
                        })
                    }).collect_view()}
                </WorldMapViewport>
            }.into_any()
        }}
    }
}

#[component]
pub fn CloudOverviewOpsPanel(
    session: CloudSession,
    #[prop(default = true)] show_map: bool,
) -> impl IntoView {
    let (power_notice, set_power_notice) = signal(None::<(String, bool)>);
    let (add_region_id, set_add_region_id) = signal("gb-lon".to_owned());

    let toggle_region_power = move |cloud_id: String, region: String, enabled: bool| {
        let proj = session.selected_project.get_untracked();
        let base = session.api_base.get_untracked();
        if proj.is_empty() {
            return;
        }
        spawn_local(async move {
            let verb = if enabled { "Waking" } else { "Sleeping" };
            set_power_notice.set(Some((format!("{verb} {region}…"), false)));
            let req = CloudRegionPowerRequest { enabled };
            match api_post::<CloudRegionPowerRequest, serde_json::Value>(
                &base,
                &format!("/v1/projects/{proj}/clouds/{cloud_id}/regions/{region}/power"),
                &req,
            )
            .await
            {
                Ok(_) => {
                    let done = if enabled { "Wake/add" } else { "Sleep ($0/h)" };
                    set_power_notice.set(Some((format!("Queued {done} for {region}."), false)));
                    load_project_resources(session, proj).await;
                }
                Err(err) => set_power_notice.set(Some((err, true))),
            }
        });
    };

    view! {
        {move || {
            if session.me.get().is_none() || session.clouds.get().is_empty() {
                return view! { <></> }.into_any();
            }
            let clouds = session.clouds.get();
            let running_count = clouds.iter().filter(|c| c.status == "running").count();
            let hourly_total: f64 = clouds.iter().map(|c| c.hourly_usd).sum();
            let online_agents = session.agents.get().iter().filter(|a| a.online && a.revoked_at.is_none()).count();
            let selected_id = session.selected_cloud.get();
            let current_cloud = clouds
                .iter()
                .find(|c| c.id == selected_id)
                .or_else(|| clouds.first())
                .cloned();

            view! {
                <section class="panel cloud-panel">
                    <div class="panel-head">
                        <div>
                            <h2>"Cloud overview & regional power"</h2>
                            <p class="panel-sub">
                                {if show_map {
                                    "Consolidated Wavey Cloud state, hourly spend, cloud topology map, and per-region sleep ($0/h) / wake controls."
                                } else {
                                    "Consolidated Wavey Cloud state, hourly spend, and per-region sleep ($0/h) / wake controls."
                                }}
                            </p>
                        </div>
                        <div class="cloud-inline">
                            <select
                                class="cloud-input"
                                prop:value=move || session.selected_cloud.get()
                                on:change=move |ev| {
                                    let cid = event_target_value(&ev);
                                    session.set_selected_cloud.set(cid.clone());
                                    let proj = session.selected_project.get_untracked();
                                    if !proj.is_empty() && !cid.is_empty() {
                                        spawn_local(async move {
                                            load_cloud_node_stats(session, proj, cid).await;
                                        });
                                    }
                                }
                            >
                                {clouds.iter().map(|c| view! {
                                    <option value=c.id.clone()>{format!("{} ({})", c.name, c.status)}</option>
                                }).collect_view()}
                            </select>
                            <button class="refresh-button" on:click=move |_| refresh_cloud_session(session)>"Sync"</button>
                        </div>
                    </div>

                    <div class="agent-strip" style="margin-bottom: 12px;">
                        <span class="status-pill ok">{format!("{running_count} / {} clouds running", clouds.len())}</span>
                        <span class="cmd-pill">{format!("${hourly_total:.3}/h total")}</span>
                        <span class="cmd-pill">{format!("{online_agents} agents online")}</span>
                    </div>

                    {move || power_notice.get().map(|(msg, is_err)| view! {
                        <div class=if is_err { "cloud-banner bad" } else { "cloud-banner ok" }>{msg}</div>
                    })}

                    {show_map.then(|| view! { <CloudTopologyMap session /> })}

                    {current_cloud.map(|c| {
                        let origin = c.topology.contributor.region.clone();
                        let paused = c.paused_regions.clone();
                        let cid_add = c.id.clone();
                        let can_power = c.status == "running";
                        let regions = c.topology.regions.clone();
                        let existing_regions: Vec<String> = regions.iter().map(|r| r.region.clone()).collect();
                        let addable: Vec<(&'static str, &'static str)> = SUPPORTED_REGIONS
                            .iter()
                            .copied()
                            .filter(|(id, _)| !existing_regions.iter().any(|r| r == id))
                            .collect();

                        view! {
                            <div class="region-power-strip">
                                {regions.into_iter().map(|r| {
                                    let is_origin = r.region == origin;
                                    let is_paused = paused.iter().any(|p| p == &r.region);
                                    let reg_id = r.region.clone();
                                    let cid = c.id.clone();
                                    let city = region_coordinates(&r.region)
                                        .map(|(_, _, name)| name.to_owned())
                                        .unwrap_or_else(|| r.region.clone());
                                    view! {
                                        <div class="region-power-chip">
                                            <div>
                                                <strong>{city}</strong>
                                                <span class="mono muted">{format!(" · {} · {}f/{}e", r.region, r.forwarders, r.edges_min)}</span>
                                            </div>
                                            {if is_origin {
                                                view! { <span class="status-pill ok">"Origin"</span> }.into_any()
                                            } else if is_paused {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="action-button primary"
                                                        disabled=!can_power
                                                        on:click=move |_| toggle_region_power(cid.clone(), reg_id.clone(), true)
                                                    >"Wake"</button>
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="action-button"
                                                        disabled=!can_power
                                                        on:click=move |_| toggle_region_power(cid.clone(), reg_id.clone(), false)
                                                    >"Sleep ($0/h)"</button>
                                                }.into_any()
                                            }}
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                            {(!addable.is_empty() && can_power).then(|| {
                                let addable_ids: Vec<String> = addable.iter().map(|(id, _)| (*id).to_owned()).collect();
                                let default_add = addable.first().map(|(id, _)| (*id).to_owned()).unwrap_or_default();
                                let default_add_btn = default_add.clone();
                                let addable_ids_btn = addable_ids.clone();
                                view! {
                                    <div class="cloud-inline" style="margin-top: 10px;">
                                        <select
                                            class="cloud-input"
                                            prop:value=move || {
                                                let cur = add_region_id.get();
                                                if addable_ids.iter().any(|x| x == &cur) {
                                                    cur
                                                } else {
                                                    default_add.clone()
                                                }
                                            }
                                            on:change=move |ev| set_add_region_id.set(event_target_value(&ev))
                                        >
                                            {addable.into_iter().map(|(id, label)| view! {
                                                <option value=id>{format!("{label} ({id})")}</option>
                                            }).collect_view()}
                                        </select>
                                        <button
                                            type="button"
                                            class="action-button"
                                            on:click=move |_| {
                                                let cur = add_region_id.get_untracked();
                                                let target = if addable_ids_btn.iter().any(|x| x == &cur) {
                                                    cur
                                                } else {
                                                    default_add_btn.clone()
                                                };
                                                toggle_region_power(cid_add.clone(), target, true);
                                            }
                                        >"Add / Wake Region"</button>
                                    </div>
                                }
                            })}
                        }
                    })}
                </section>
            }.into_any()
        }}
    }
}

#[component]
pub fn CloudNodeTelemetryPanel(session: CloudSession) -> impl IntoView {
    view! {
        {move || {
            if session.me.get().is_none() || session.selected_cloud.get().is_empty() {
                return view! { <></> }.into_any();
            }
            view! {
                <section class="panel cloud-panel">
                    <div class="panel-head">
                        <div>
                            <h2>"Live per-node host, network & VPU telemetry"</h2>
                            <p class="panel-sub">"CPU, memory, disk, NIC throughput, kernel UDP drops, and NETINT Quadra VPU load from /nodes/stats."</p>
                        </div>
                        <button class="refresh-button" on:click=move |_| refresh_cloud_node_stats(session)>"Probe nodes"</button>
                    </div>
                    {move || session.node_stats_error.get().map(|err| view! {
                        <div class="cloud-banner bad">{err}</div>
                    })}
                    {move || match session.node_stats.get() {
                        None => view! { <p class="muted">"No live node stats loaded yet for the selected cloud."</p> }.into_any(),
                        Some(resp) => {
                            let items = resp.items;
                            if items.is_empty() {
                                return view! { <p class="muted">"No nodes reported for this cloud."</p> }.into_any();
                            }
                            view! {
                                <div class="table-wrap">
                                    <table class="data-table">
                                        <thead>
                                            <tr>
                                                <th>"Node"</th>
                                                <th>"Region / Role"</th>
                                                <th>"State / Source"</th>
                                                <th>"CPU / RAM / Disk"</th>
                                                <th>"NIC RX / TX"</th>
                                                <th>"UDP err / VPU"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {items.into_iter().map(|n| {
                                                let tone = if n.state == "ready" { "ok" } else if n.state == "degraded" { "warn" } else { "bad" };
                                                let host_col = n.stats.as_ref().and_then(|s| s.host.as_ref()).map(|h| {
                                                    format!("{:.0}% · {:.0}% · {:.0}%", h.cpu.total_pct, h.memory.used_pct, h.disk.root_used_pct)
                                                }).unwrap_or_else(|| "—".to_owned());
                                                let nic_col = n.stats.as_ref().and_then(|s| s.host.as_ref()).map(|h| {
                                                    format!("{} / {}", format_bps_compact(h.network.rx_bps), format_bps_compact(h.network.tx_bps))
                                                }).unwrap_or_else(|| "—".to_owned());
                                                let udp_vpu = {
                                                    let udp = n.stats.as_ref().and_then(|s| s.host.as_ref()).map(|h| {
                                                        h.udp.in_errors + h.udp.rcvbuf_errors + h.udp.softnet_dropped
                                                    }).unwrap_or(0);
                                                    let vpu = n.stats.as_ref().and_then(|s| s.vpu.as_ref()).filter(|v| v.present).map(|v| {
                                                        format!(" · VPU {:.0}°C enc {:.0}%", v.temp_c, v.encoder_load_pct)
                                                    }).unwrap_or_default();
                                                    format!("{udp} err{vpu}")
                                                };
                                                view! {
                                                    <tr>
                                                        <td>
                                                            <strong class="mono">{n.name}</strong>
                                                            <div class="muted mono">{n.ipv4.unwrap_or_else(|| n.plan.clone())}</div>
                                                        </td>
                                                        <td class="mono">{format!("{} · {}", n.region, n.role)}</td>
                                                        <td>
                                                            <span class=format!("status-pill {tone}")>{n.state}</span>
                                                            <div class="muted mono">{n.source}</div>
                                                        </td>
                                                        <td class="mono">{host_col}</td>
                                                        <td class="mono">{nic_col}</td>
                                                        <td class="mono">{udp_vpu}</td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }
                    }}
                </section>
            }.into_any()
        }}
    }
}

// ── Slim Customer-Facing Wavey App (`wavey.io/app`) ──────────────────────────

#[component]
fn CustomerAuthGate(session: CloudSession) -> impl IntoView {
    let initial_signup = web_sys::window()
        .and_then(|w| w.location().pathname().ok())
        .is_some_and(|p| {
            let trimmed = p.trim_matches('/');
            trimmed == "signup" || trimmed == "app/signup"
        });
    let (auth_mode, set_auth_mode) = signal(if initial_signup { "signup" } else { "magic" });
    let (email, set_email) = signal(String::new());
    let (password, set_password) = signal(String::new());
    let (invite_code, set_invite_code) = signal(String::new());
    let (full_name, set_full_name) = signal(String::new());
    let (org_name, set_org_name) = signal(String::new());
    let (magic_code, set_magic_code) = signal(String::new());
    let (magic_waiting, set_magic_waiting) = signal(false);
    let (notice, set_notice) = signal(None::<(String, bool)>);

    // Handle emailed magic link confirmation (`/auth/magic?token=...`).
    if let Some(token) = query_param("token") {
        let is_magic_path = web_sys::window()
            .and_then(|w| w.location().pathname().ok())
            .is_some_and(|p| p.contains("/auth/magic"));
        if is_magic_path {
            let base = session.api_base.get_untracked();
            spawn_local(async move {
                set_notice.set(Some(("Confirming sign-in link…".to_owned(), false)));
                let req = MagicLinkConsumeBody { token };
                match api_post::<MagicLinkConsumeBody, MagicLinkConsumeResponse>(
                    &base,
                    "/v1/auth/magic/consume",
                    &req,
                )
                .await
                {
                    Ok(_) => {
                        set_notice.set(Some(("Signed in via Wavey ID.".to_owned(), false)));
                        refresh_cloud_session(session);
                    }
                    Err(err) => set_notice.set(Some((err, true))),
                }
            });
        }
    }

    // Background poll while waiting for magic link click.
    Interval::new(2_500, move || {
        if !magic_waiting.get_untracked() || session.me.get_untracked().is_some() {
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = MagicLinkPollBody { code: None };
            if let Ok(resp) =
                api_post::<MagicLinkPollBody, MagicLinkPollResponse>(&base, "/v1/auth/magic/poll", &req)
                    .await
            {
                if resp.status == "complete" {
                    set_magic_waiting.set(false);
                    refresh_cloud_session(session);
                } else if resp.status == "verification_required" {
                    set_notice.set(Some((
                        resp.message.unwrap_or_else(|| {
                            "Opened on another device — enter the 6-digit code from your email.".to_owned()
                        }),
                        false,
                    )));
                } else if resp.status == "expired" || resp.status == "locked" {
                    set_magic_waiting.set(false);
                    set_notice.set(Some((
                        resp.message.unwrap_or_else(|| format!("Sign-in link {}.", resp.status)),
                        true,
                    )));
                }
            }
        });
    })
    .forget();

    let send_magic = move |_| {
        let addr = email.get_untracked().trim().to_owned();
        if addr.is_empty() {
            set_notice.set(Some(("Enter your email address.".to_owned(), true)));
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = MagicLinkRequestBody { email: addr };
            match api_post::<MagicLinkRequestBody, MagicLinkRequestResponse>(
                &base,
                "/v1/auth/magic/request",
                &req,
            )
            .await
            {
                Ok(resp) => {
                    set_magic_waiting.set(true);
                    set_notice.set(Some((
                        format!(
                            "Sign-in link & 6-digit code sent (valid {}s). Click the link or enter the code below.",
                            resp.expires_in_seconds
                        ),
                        false,
                    )));
                }
                Err(err) => set_notice.set(Some((err, true))),
            }
        });
    };

    let verify_code = move |_| {
        let digits: String = magic_code
            .get_untracked()
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        if digits.len() < 6 {
            set_notice.set(Some(("Enter the 6-digit code from your email.".to_owned(), true)));
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = MagicLinkPollBody { code: Some(digits) };
            match api_post::<MagicLinkPollBody, MagicLinkPollResponse>(
                &base,
                "/v1/auth/magic/poll",
                &req,
            )
            .await
            {
                Ok(resp) if resp.status == "complete" => {
                    set_magic_waiting.set(false);
                    set_magic_code.set(String::new());
                    refresh_cloud_session(session);
                }
                Ok(resp) => {
                    set_notice.set(Some((
                        resp.message.unwrap_or_else(|| format!("Status: {}", resp.status)),
                        true,
                    )));
                }
                Err(err) => set_notice.set(Some((err, true))),
            }
        });
    };

    let submit_password_login = move |_| {
        let addr = email.get_untracked().trim().to_owned();
        let pw = password.get_untracked();
        if addr.is_empty() || pw.is_empty() {
            set_notice.set(Some(("Enter email and password.".to_owned(), true)));
            return;
        }
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = LoginRequest {
                email: addr,
                password: pw,
            };
            match api_post::<LoginRequest, MeResponse>(&base, "/v1/auth/login", &req).await {
                Ok(_) => {
                    set_password.set(String::new());
                    refresh_cloud_session(session);
                }
                Err(err) => set_notice.set(Some((err, true))),
            }
        });
    };

    let submit_signup = move |_| {
        let addr = email.get_untracked().trim().to_owned();
        let pw = password.get_untracked();
        let code = invite_code.get_untracked().trim().to_owned();
        if addr.is_empty() || pw.len() < 12 || code.is_empty() {
            set_notice.set(Some((
                "Enter invite code, email, and a password of at least 12 characters.".to_owned(),
                true,
            )));
            return;
        }
        let name_val = full_name.get_untracked().trim().to_owned();
        let org_val = org_name.get_untracked().trim().to_owned();
        let base = session.api_base.get_untracked();
        spawn_local(async move {
            let req = SignupRequest {
                invite_code: code,
                email: addr,
                password: pw,
                name: if name_val.is_empty() { None } else { Some(name_val) },
                org_name: if org_val.is_empty() { None } else { Some(org_val) },
                turnstile_token: String::new(),
            };
            match api_post::<SignupRequest, MeResponse>(&base, "/v1/auth/signup", &req).await {
                Ok(_) => {
                    set_password.set(String::new());
                    refresh_cloud_session(session);
                }
                Err(err) => set_notice.set(Some((err, true))),
            }
        });
    };

    view! {
        <div class="customer-auth-shell">
            <div class="customer-auth-card">
                <div class="customer-auth-brand">
                    <img
                        class="brand-bird"
                        src="/_mc/needletail-mark-128.png"
                        width="34"
                        height="34"
                        alt=""
                    />
                    <div>
                        <span class="brand-name">"WAVEY"</span>
                        <span class="brand-sub">"API KEYS & PRIVATE CLOUDS"</span>
                    </div>
                </div>

                <div class="obs-seg" role="tablist" aria-label="Authentication mode" style="margin-bottom: 16px;">
                    <button type="button" class:active=move || auth_mode.get() == "magic" on:click=move |_| set_auth_mode.set("magic")>"Wavey ID"</button>
                    <button type="button" class:active=move || auth_mode.get() == "signup" on:click=move |_| set_auth_mode.set("signup")>"Sign up"</button>
                    <button type="button" class:active=move || auth_mode.get() == "password" on:click=move |_| set_auth_mode.set("password")>"Password"</button>
                </div>

                {move || session.status_error.get().map(|err| view! {
                    <div class="cloud-banner bad">{err}</div>
                })}
                {move || notice.get().map(|(msg, err)| view! {
                    <div class=if err { "cloud-banner bad" } else { "cloud-banner ok" }>{msg}</div>
                })}

                {move || match auth_mode.get() {
                    "signup" => view! {
                        <div class="customer-form-stack">
                            <label class="cloud-field">
                                <span>"Invite code"</span>
                                <input class="cloud-input" placeholder="WVY-XXXX" prop:value=move || invite_code.get() on:input=move |ev| set_invite_code.set(event_target_value(&ev)) />
                            </label>
                            <label class="cloud-field">
                                <span>"Work email"</span>
                                <input class="cloud-input" type="email" placeholder="you@studio.com" prop:value=move || email.get() on:input=move |ev| set_email.set(event_target_value(&ev)) />
                            </label>
                            <label class="cloud-field">
                                <span>"Password (12+ chars)"</span>
                                <input class="cloud-input" type="password" placeholder="••••••••••••" prop:value=move || password.get() on:input=move |ev| set_password.set(event_target_value(&ev)) />
                            </label>
                            <label class="cloud-field">
                                <span>"Your name (optional)"</span>
                                <input class="cloud-input" placeholder="Jamie" prop:value=move || full_name.get() on:input=move |ev| set_full_name.set(event_target_value(&ev)) />
                            </label>
                            <label class="cloud-field">
                                <span>"Organisation (optional)"</span>
                                <input class="cloud-input" placeholder="Studio Name" prop:value=move || org_name.get() on:input=move |ev| set_org_name.set(event_target_value(&ev)) />
                            </label>
                            <button type="button" class="action-button primary" on:click=submit_signup>"Create Wavey Account"</button>
                        </div>
                    }.into_any(),
                    "password" => view! {
                        <div class="customer-form-stack">
                            <label class="cloud-field">
                                <span>"Email"</span>
                                <input class="cloud-input" type="email" placeholder="you@studio.com" prop:value=move || email.get() on:input=move |ev| set_email.set(event_target_value(&ev)) />
                            </label>
                            <label class="cloud-field">
                                <span>"Password"</span>
                                <input class="cloud-input" type="password" placeholder="••••••••••••" prop:value=move || password.get() on:input=move |ev| set_password.set(event_target_value(&ev)) />
                            </label>
                            <button type="button" class="action-button primary" on:click=submit_password_login>"Sign In"</button>
                        </div>
                    }.into_any(),
                    _ => view! {
                        <div class="customer-form-stack">
                            <p class="panel-sub">"Enter your email to sign in or create an account with a one-click link or 6-digit code."</p>
                            <label class="cloud-field">
                                <span>"Email"</span>
                                <input class="cloud-input" type="email" placeholder="you@studio.com" prop:value=move || email.get() on:input=move |ev| set_email.set(event_target_value(&ev)) />
                            </label>
                            <button type="button" class="action-button primary" on:click=send_magic>"Continue with Wavey ID"</button>
                            {move || magic_waiting.get().then(|| view! {
                                <div class="cloud-inline" style="margin-top: 8px;">
                                    <input
                                        class="cloud-input"
                                        placeholder="6-digit code"
                                        prop:value=move || magic_code.get()
                                        on:input=move |ev| set_magic_code.set(event_target_value(&ev))
                                    />
                                    <button type="button" class="action-button primary" on:click=verify_code>"Verify"</button>
                                </div>
                            })}
                        </div>
                    }.into_any(),
                }}

                <div class="customer-auth-foot">
                    <a href=DEFAULT_STATUS_URL>"Live mesh status ↗"</a>
                    <a href="https://wavey.io">"wavey.io ↗"</a>
                </div>
            </div>
        </div>
    }
}

#[component]
pub fn CustomerAppShell(session: CloudSession) -> impl IntoView {
    let initial_pathname = web_sys::window()
        .and_then(|w| w.location().pathname().ok())
        .unwrap_or_default();
    let initial_hash = web_sys::window()
        .and_then(|w| w.location().hash().ok())
        .unwrap_or_default();
    let (tab, set_tab) = signal(customer_tab_from_location(&initial_pathname, &initial_hash));
    let ops_redirect = ops_redirect_for_customer_path(&initial_pathname, &session.ops_ui_base.get_untracked());

    if let Some(window) = web_sys::window() {
        let on_hash_change = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
            let p = web_sys::window()
                .and_then(|w| w.location().pathname().ok())
                .unwrap_or_default();
            let h = web_sys::window()
                .and_then(|w| w.location().hash().ok())
                .unwrap_or_default();
            set_tab.set(customer_tab_from_location(&p, &h));
        });
        window.set_onhashchange(Some(on_hash_change.as_ref().unchecked_ref()));
        on_hash_change.forget();
    }

    view! {
        {move || {
            if !session.initialized.get() && session.busy.get() {
                return view! {
                    <div class="customer-auth-shell">
                        <div class="customer-auth-card">
                            <p class="muted">"Loading Wavey…"</p>
                        </div>
                    </div>
                }.into_any();
            }
            let Some(me) = session.me.get() else {
                return view! { <CustomerAuthGate session /> }.into_any();
            };
            let is_staff = me.user.is_admin || me.user.email.to_ascii_lowercase().ends_with("@wavey.ai");
            let redirect_banner = ops_redirect.clone();

            view! {
                <div class="app-shell customer-shell">
                    <aside class="sidebar">
                        <a
                            class="brand-lockup"
                            href="#keys"
                            on:click=move |_| set_tab.set(CustomerTab::Keys)
                        >
                            <img
                                class="brand-bird"
                                src="/_mc/needletail-mark-128.png"
                                srcset="/_mc/needletail-mark-128.png 1x, /_mc/needletail-mark-256.png 2x"
                                width="36"
                                height="36"
                                alt=""
                            />
                            <div class="brand-copy">
                                <span class="brand-name">"WAVEY"</span>
                                <span class="brand-sub">"CUSTOMER CONSOLE"</span>
                            </div>
                        </a>

                        <nav class="primary-nav" aria-label="Wavey customer navigation">
                            <span class="nav-section-label">"BUILD"</span>
                            <a
                                href="#keys"
                                class:active=move || tab.get() == CustomerTab::Keys
                                on:click=move |_| set_tab.set(CustomerTab::Keys)
                            >
                                <span class="nav-label">"API keys"</span>
                                <span class="nav-badge">{move || {
                                    let n = session.keys.get().iter().filter(|k| k.revoked_at.is_none()).count();
                                    if n > 0 { n.to_string() } else { String::new() }
                                }}</span>
                            </a>
                            <a
                                href="#deploy"
                                class:active=move || tab.get() == CustomerTab::Deploy
                                on:click=move |_| set_tab.set(CustomerTab::Deploy)
                            >
                                <span class="nav-label">"Private clouds"</span>
                                <span class="nav-badge">{move || {
                                    let n = session.clouds.get().len();
                                    if n > 0 { n.to_string() } else { String::new() }
                                }}</span>
                            </a>
                            <span class="nav-section-label">"ACCOUNT"</span>
                            <a
                                href="#account"
                                class:active=move || tab.get() == CustomerTab::Account
                                on:click=move |_| set_tab.set(CustomerTab::Account)
                            >
                                <span class="nav-label">"Account & billing"</span>
                            </a>
                        </nav>

                        <div class="sidebar-feeds">
                            {is_staff.then(|| view! {
                                <a
                                    class="dashboard-switch-link"
                                    href=move || session.ops_ui_base.get()
                                    title="Open consolidated Wavey Operations (metrics, uptime, maps, fleet)"
                                >
                                    <span>"Wavey Ops"</span>
                                    <span class="mono">"↗"</span>
                                </a>
                            })}
                            <a class="dashboard-switch-link" href=DEFAULT_STATUS_URL>
                                <span>"Mesh Status"</span>
                                <span class="mono">"↗"</span>
                            </a>
                            <div class="sidebar-meta">
                                <span>{me.user.email.clone()}</span>
                            </div>
                        </div>
                    </aside>

                    <div class="workspace">
                        <header class="workspace-bar">
                            <div class="page-identity">
                                <span class="page-identity-kicker">"WAVEY"</span>
                                <h1>{move || tab.get().title()}</h1>
                            </div>
                            <div class="workspace-actions">
                                <button
                                    class="refresh-button"
                                    disabled=move || session.busy.get()
                                    on:click=move |_| refresh_cloud_session(session)
                                >
                                    {move || if session.busy.get() { "Syncing…" } else { "Refresh" }}
                                </button>
                            </div>
                        </header>

                        <main class="page-stage">
                            {redirect_banner.map(|url| view! {
                                <div class="cloud-banner ok" style="margin-bottom: 14px; display: flex; align-items: center; justify-content: space-between; gap: 12px;">
                                    <span>"Metrics, uptime, fleet maps, and server telemetry now live in Wavey Operations."</span>
                                    <a class="action-button primary" href=url>"Open in Wavey Ops ↗"</a>
                                </div>
                            })}
                            {move || match tab.get() {
                                CustomerTab::Keys => view! { <KeysPage session /> }.into_any(),
                                CustomerTab::Deploy => view! { <DeployPage session /> }.into_any(),
                                CustomerTab::Account => view! { <AccountPage session /> }.into_any(),
                            }}
                        </main>
                    </div>
                </div>
            }.into_any()
        }}
    }
}
