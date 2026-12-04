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
use leptos::prelude::*;
use needletail_mission_control::cloud::{
    api_url, cloud_ui_url_for_slug, parse_api_error, preset_topology, recommended_caps,
    topology_hourly_usd, topology_node_count, ApiKeyCreateRequest, ApiKeyCreateResponse,
    ApiKeyItem, BillingCheckoutRequest, BillingCheckoutResponse, BillingPortalRequest,
    BillingPortalResponse, BillingStatusResponse, CloudAgent, CloudCreateRequest,
    CloudDeployRequest, CloudItem, CloudPresetId, CloudProject, CloudScaleRequest,
    CloudTeardownRequest, ListEnvelope, LoginRequest, MagicLinkPollBody, MagicLinkPollResponse,
    MagicLinkRequestBody, MagicLinkRequestResponse, MeResponse, ProjectCreateRequest,
    DEFAULT_CLOUD_UI_URL, SUPPORTED_REGIONS,
};
use serde::{de::DeserializeOwned, Serialize};
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy)]
pub struct CloudSession {
    pub api_base: ReadSignal<String>,
    pub set_api_base: WriteSignal<String>,
    pub cloud_ui_base: ReadSignal<String>,
    pub set_cloud_ui_base: WriteSignal<String>,
    pub me: ReadSignal<Option<MeResponse>>,
    pub set_me: WriteSignal<Option<MeResponse>>,
    pub projects: ReadSignal<Vec<CloudProject>>,
    pub set_projects: WriteSignal<Vec<CloudProject>>,
    pub selected_project: ReadSignal<String>,
    pub set_selected_project: WriteSignal<String>,
    pub agents: ReadSignal<Vec<CloudAgent>>,
    pub set_agents: WriteSignal<Vec<CloudAgent>>,
    pub clouds: ReadSignal<Vec<CloudItem>>,
    pub set_clouds: WriteSignal<Vec<CloudItem>>,
    pub keys: ReadSignal<Vec<ApiKeyItem>>,
    pub set_keys: WriteSignal<Vec<ApiKeyItem>>,
    pub billing: ReadSignal<Option<BillingStatusResponse>>,
    pub set_billing: WriteSignal<Option<BillingStatusResponse>>,
    pub status_error: ReadSignal<Option<String>>,
    pub set_status_error: WriteSignal<Option<String>>,
    pub busy: ReadSignal<bool>,
    pub set_busy: WriteSignal<bool>,
}

fn initial_cloud_ui_base() -> String {
    if let Some(search) = web_sys::window().and_then(|w| w.location().search().ok()) {
        for pair in search.trim_start_matches('?').split('&') {
            if let Some(raw) = pair.strip_prefix("cloud_ui=") {
                let decoded = raw.replace("%3A", ":").replace("%2F", "/");
                if decoded.starts_with("http://") || decoded.starts_with("https://") {
                    return decoded.trim_end_matches('/').to_owned();
                }
            }
        }
    }
    DEFAULT_CLOUD_UI_URL.to_owned()
}

pub fn create_cloud_session() -> CloudSession {
    let (api_base, set_api_base) = signal(String::new());
    let (cloud_ui_base, set_cloud_ui_base) = signal(initial_cloud_ui_base());
    let (me, set_me) = signal(None::<MeResponse>);
    let (projects, set_projects) = signal(Vec::<CloudProject>::new());
    let (selected_project, set_selected_project) = signal(String::new());
    let (agents, set_agents) = signal(Vec::<CloudAgent>::new());
    let (clouds, set_clouds) = signal(Vec::<CloudItem>::new());
    let (keys, set_keys) = signal(Vec::<ApiKeyItem>::new());
    let (billing, set_billing) = signal(None::<BillingStatusResponse>);
    let (status_error, set_status_error) = signal(None::<String>);
    let (busy, set_busy) = signal(false);

    CloudSession {
        api_base,
        set_api_base,
        cloud_ui_base,
        set_cloud_ui_base,
        me,
        set_me,
        projects,
        set_projects,
        selected_project,
        set_selected_project,
        agents,
        set_agents,
        clouds,
        set_clouds,
        keys,
        set_keys,
        billing,
        set_billing,
        status_error,
        set_status_error,
        busy,
        set_busy,
    }
}

async fn api_get<T: DeserializeOwned>(base: &str, path: &str) -> Result<T, String> {
    let url = api_url(base, path);
    let resp = Request::get(&url)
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
                if let Ok(bill) = api_get::<BillingStatusResponse>(&base, "/v1/billing/status").await
                {
                    session.set_billing.set(Some(bill));
                }
            }
            Err(err) => {
                session.set_me.set(None);
                session.set_projects.set(Vec::new());
                session.set_clouds.set(Vec::new());
                session.set_keys.set(Vec::new());
                session.set_agents.set(Vec::new());
                session.set_billing.set(None);
                if !err.starts_with("HTTP 401") {
                    session.set_status_error.set(Some(err));
                } else {
                    session.set_status_error.set(None);
                }
            }
        }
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
        session.set_clouds.set(list.items);
    }
    if let Ok(list) = api_get::<ListEnvelope<ApiKeyItem>>(
        &base,
        &format!("/v1/projects/{project_id}/keys"),
    )
    .await
    {
        session.set_keys.set(list.items);
    }
}

fn cloud_status_tone(status: &str) -> &'static str {
    match status {
        "running" => "ok",
        "deploying" | "scaling" | "upgrading" | "tearing_down" => "warn",
        "failed" => "bad",
        _ => "muted",
    }
}

// ── Provision & Clouds Page (#deploy) ────────────────────────────────────────

#[component]
pub fn DeployPage(session: CloudSession) -> impl IntoView {
    let (preset_id, set_preset_id) = signal(CloudPresetId::Transatlantic);
    let (starter_region, set_starter_region) = signal("us-east".to_owned());
    let (cloud_name, set_cloud_name) = signal("transatlantic".to_owned());
    let (cloud_kind, set_cloud_kind) = signal("hosted".to_owned());
    let (selected_agent, set_selected_agent) = signal(String::new());
    let (new_project_name, set_new_project_name) = signal(String::new());
    let (action_notice, set_action_notice) = signal(None::<(String, bool)>);
    let (teardown_confirm, set_teardown_confirm) = signal(String::new());

    let create_cloud = move |deploy_now: bool| {
        let proj = session.selected_project.get_untracked();
        if proj.is_empty() {
            set_action_notice.set(Some(("Select or create a project first.".to_owned(), true)));
            return;
        }
        let name = cloud_name.get_untracked().trim().to_owned();
        if name.is_empty() {
            set_action_notice.set(Some(("Enter a cloud name.".to_owned(), true)));
            return;
        }
        let preset = preset_id.get_untracked();
        let region = starter_region.get_untracked();
        let kind = cloud_kind.get_untracked();
        let agent_val = selected_agent.get_untracked();
        let topology = preset_topology(preset, Some(&region));
        let caps = recommended_caps(&topology);
        let base = session.api_base.get_untracked();

        spawn_local(async move {
            set_action_notice.set(Some(("Creating cloud…".to_owned(), false)));
            let req = CloudCreateRequest {
                name: name.clone(),
                kind: kind.clone(),
                agent_id: if agent_val.is_empty() {
                    None
                } else {
                    Some(agent_val)
                },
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
                            watchdog_hours: if kind == "hosted" { None } else { Some(4) },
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
                            format!("Created draft cloud '{}' ({})", created.name, created.id),
                            false,
                        )));
                    }
                    load_project_resources(session, proj).await;
                }
                Err(err) => set_action_notice.set(Some((err, true))),
            }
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
                                    <p class="panel-sub">"Connect your Wavey ID (Zeroth) or account session on the Account & Billing page to create, deploy, scale, and tear down Needletail meshes."</p>
                                </div>
                                <a class="action-button" href="#account">"Open Account & Sign In"</a>
                            </div>
                        </section>
                    }.into_any();
                }

                let current_topo = preset_topology(preset_id.get(), Some(&starter_region.get()));
                let (n_min, n_max) = topology_node_count(&current_topo);
                let (h_min, h_max) = topology_hourly_usd(&current_topo);
                let monthly_min = (h_min * 730.0).round() as u64;

                view! {
                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Project & Orchestration Agents"</h2>
                                <p class="panel-sub">"Select the active Wavey Cloud project and verify online wavey-agent daemons."</p>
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
                                                {format!("{} ({}) · {} · {}", a.name, a.kind, if a.online { "online" } else { "offline" }, host)}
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
                                <h2>"Provision Mesh Cloud"</h2>
                                <p class="panel-sub">"Dedicated Linode CPU nodes with regional private VLANs (10.90.x.0/24) and optional WireGuard management subnet (10.100.0.0/24)."</p>
                            </div>
                        </div>

                        <div class="preset-grid">
                            {CloudPresetId::ALL.into_iter().map(|p| {
                                let active = move || preset_id.get() == p;
                                view! {
                                    <button
                                        type="button"
                                        class=move || if active() { "preset-card on" } else { "preset-card" }
                                        on:click=move |_| {
                                            set_preset_id.set(p);
                                            set_cloud_name.set(p.as_str().to_owned());
                                        }
                                    >
                                        <span class="preset-title">{p.label()}</span>
                                        <span class="preset-summary">{p.summary()}</span>
                                    </button>
                                }
                            }).collect_view()}
                        </div>

                        <div class="cloud-form-grid">
                            <label class="cloud-field">
                                <span>"Cloud name"</span>
                                <input
                                    class="cloud-input"
                                    prop:value=move || cloud_name.get()
                                    on:input=move |ev| set_cloud_name.set(event_target_value(&ev))
                                />
                            </label>
                            <label class="cloud-field">
                                <span>"Deployment mode"</span>
                                <select
                                    class="cloud-input"
                                    prop:value=move || cloud_kind.get()
                                    on:change=move |ev| set_cloud_kind.set(event_target_value(&ev))
                                >
                                    <option value="hosted">"Wavey Cloud Hosted (indefinite, no watchdog)"</option>
                                    <option value="byo">"BYO Linode (4h lab watchdog)"</option>
                                </select>
                            </label>
                            {move || (preset_id.get() == CloudPresetId::Starter).then(|| view! {
                                <label class="cloud-field">
                                    <span>"Starter region"</span>
                                    <select
                                        class="cloud-input"
                                        prop:value=move || starter_region.get()
                                        on:change=move |ev| set_starter_region.set(event_target_value(&ev))
                                    >
                                        {SUPPORTED_REGIONS.into_iter().map(|(id, label)| view! {
                                            <option value=id>{format!("{label} ({id})")}</option>
                                        }).collect_view()}
                                    </select>
                                </label>
                            })}
                            <label class="cloud-field">
                                <span>"Agent (optional for hosted)"</span>
                                <select
                                    class="cloud-input"
                                    prop:value=move || selected_agent.get()
                                    on:change=move |ev| set_selected_agent.set(event_target_value(&ev))
                                >
                                    <option value="">"Auto / default agent"</option>
                                    {move || session.agents.get().into_iter().filter(|a| a.revoked_at.is_none()).map(|a| view! {
                                        <option value=a.id.clone()>{format!("{} ({})", a.name, a.kind)}</option>
                                    }).collect_view()}
                                </select>
                            </label>
                        </div>

                        <div class="cloud-estimate-bar">
                            <span>{format!("Estimate: {}–{} dedicated nodes · ${:.3}/h – ${:.3}/h (~${}/mo)", n_min, n_max, h_min, h_max, monthly_min)}</span>
                            <div class="cloud-inline">
                                <button class="action-button" on:click=move |_| create_cloud(false)>"Save Draft"</button>
                                <button class="action-button primary" on:click=move |_| create_cloud(true)>"Create & Deploy"</button>
                            </div>
                        </div>
                    </section>

                    <section class="panel cloud-panel">
                        <div class="panel-head">
                            <div>
                                <h2>"Deployed Clouds"</h2>
                                <p class="panel-sub">"Live cloud lifecycle state, active jobs, per-region edge scaling, and teardown."</p>
                            </div>
                        </div>
                        {move || {
                            let list = session.clouds.get();
                            if list.is_empty() {
                                return view! { <p class="muted">"No clouds in this project yet."</p> }.into_any();
                            }
                            view! {
                                <div class="table-wrap">
                                    <table class="data-table">
                                        <thead>
                                            <tr>
                                                <th>"Cloud"</th>
                                                <th>"Status"</th>
                                                <th>"Regions"</th>
                                                <th>"Hourly"</th>
                                                <th>"Watchdog"</th>
                                                <th>"Actions"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {list.into_iter().map(|c| {
                                                let tone = cloud_status_tone(&c.status);
                                                let regions_str = c.topology.regions.iter().map(|r| format!("{}:{}e", r.region, r.edges_min)).collect::<Vec<_>>().join(", ");
                                                let watchdog_str = c.watchdog_deadline.clone().unwrap_or_else(|| if c.kind == "hosted" { "indefinite".to_owned() } else { "—".to_owned() });
                                                let cid_dep = c.id.clone();
                                                let ckind_dep = c.kind.clone();
                                                let cid_scale = c.id.clone();
                                                let first_reg = c.topology.regions.first().cloned();
                                                let cid_td = c.id.clone();
                                                let cname_td = c.name.clone();
                                                let status_now = c.status.clone();

                                                view! {
                                                    <tr>
                                                        <td>
                                                            <strong>{c.name.clone()}</strong>
                                                            <div class="muted">{format!("{} · {}", c.kind, c.run_id.clone().unwrap_or_else(|| "no run".to_owned()))}</div>
                                                        </td>
                                                        <td><span class=format!("status-pill {tone}")>{c.status.clone()}</span></td>
                                                        <td class="mono">{regions_str}</td>
                                                        <td class="mono">{format!("${:.3}/h", c.hourly_usd)}</td>
                                                        <td class="mono">{watchdog_str}</td>
                                                        <td>
                                                            <div class="cloud-inline">
                                                                {(status_now == "draft" || status_now == "down").then(|| {
                                                                    let cid = cid_dep.clone();
                                                                    let ckind = ckind_dep.clone();
                                                                    view! {
                                                                        <button class="action-button primary" on:click=move |_| {
                                                                            let proj = session.selected_project.get_untracked();
                                                                            let base = session.api_base.get_untracked();
                                                                            let cid = cid.clone();
                                                                            let req = CloudDeployRequest { watchdog_hours: if ckind == "hosted" { None } else { Some(4) } };
                                                                            spawn_local(async move {
                                                                                match api_post::<CloudDeployRequest, serde_json::Value>(&base, &format!("/v1/projects/{proj}/clouds/{cid}/deploy"), &req).await {
                                                                                    Ok(_) => {
                                                                                        set_action_notice.set(Some(("Deploy queued.".to_owned(), false)));
                                                                                        load_project_resources(session, proj).await;
                                                                                    }
                                                                                    Err(e) => set_action_notice.set(Some((e, true))),
                                                                                }
                                                                            });
                                                                        }>"Deploy"</button>
                                                                    }
                                                                })}
                                                                {(status_now == "running").then(|| {
                                                                    let cid = cid_scale.clone();
                                                                    let reg = first_reg.clone();
                                                                    view! {
                                                                        <button class="action-button" on:click=move |_| {
                                                                            let Some(r) = reg.clone() else { return };
                                                                            let proj = session.selected_project.get_untracked();
                                                                            let base = session.api_base.get_untracked();
                                                                            let cid = cid.clone();
                                                                            let next_edges = (r.edges_min + 1).min(r.edges_max.max(r.edges_min + 1));
                                                                            let req = CloudScaleRequest { region: r.region.clone(), edges: next_edges };
                                                                            spawn_local(async move {
                                                                                match api_post::<CloudScaleRequest, serde_json::Value>(&base, &format!("/v1/projects/{proj}/clouds/{cid}/scale"), &req).await {
                                                                                    Ok(_) => {
                                                                                        set_action_notice.set(Some((format!("Queued scale {} -> {} edges", r.region, next_edges), false)));
                                                                                        load_project_resources(session, proj).await;
                                                                                    }
                                                                                    Err(e) => set_action_notice.set(Some((e, true))),
                                                                                }
                                                                            });
                                                                        }>"Scale +1"</button>
                                                                    }
                                                                })}
                                                                {(status_now == "running" || status_now == "failed" || status_now == "deploying").then(|| {
                                                                    let cid = cid_td.clone();
                                                                    let cname = cname_td.clone();
                                                                    view! {
                                                                        <button class="action-button danger" on:click=move |_| {
                                                                            if teardown_confirm.get_untracked() != cname {
                                                                                set_teardown_confirm.set(cname.clone());
                                                                                set_action_notice.set(Some((format!("Click Tear Down again to confirm deleting Linodes for '{}'", cname), true)));
                                                                                return;
                                                                            }
                                                                            set_teardown_confirm.set(String::new());
                                                                            let proj = session.selected_project.get_untracked();
                                                                            let base = session.api_base.get_untracked();
                                                                            let cid = cid.clone();
                                                                            let req = CloudTeardownRequest { confirm: cname.clone() };
                                                                            let cname_msg = cname.clone();
                                                                            spawn_local(async move {
                                                                                match api_post::<CloudTeardownRequest, serde_json::Value>(&base, &format!("/v1/projects/{proj}/clouds/{cid}/teardown"), &req).await {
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
                                                            </div>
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

#[component]
pub fn KeysPage(session: CloudSession) -> impl IntoView {
    let (key_name, set_key_name) = signal(String::new());
    let (minted_secret, set_minted_secret) = signal(None::<(String, String)>);
    let (notice, set_notice) = signal(None::<(String, bool)>);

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

    view! {
        <div class="cloud-page">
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
                        placeholder="Same-origin (/v1/*) or https://api.wavey.io"
                        prop:value=move || session.api_base.get()
                        on:input=move |ev| session.set_api_base.set(event_target_value(&ev))
                    />
                    <button class="action-button" on:click=move |_| refresh_cloud_session(session)>"Reconnect"</button>
                </div>
                <div class="cloud-form-grid" style="margin-top: 10px;">
                    <label class="cloud-field">
                        <span>"Wavey Cloud UI URL (for dashboard switcher)"</span>
                        <div class="cloud-inline">
                            <input
                                class="cloud-input"
                                placeholder="https://app.wavey.io"
                                prop:value=move || session.cloud_ui_base.get()
                                on:input=move |ev| session.set_cloud_ui_base.set(event_target_value(&ev))
                            />
                            <a
                                class="action-button"
                                href=move || cloud_ui_url_for_slug(&session.cloud_ui_base.get(), "account")
                            >
                                "Open Wavey Cloud UI ↗"
                            </a>
                        </div>
                    </label>
                </div>
                {move || session.status_error.get().map(|err| view! {
                    <div class="cloud-banner bad">{err}</div>
                })}
                {move || auth_msg.get().map(|(msg, err)| view! {
                    <div class=if err { "cloud-banner bad" } else { "cloud-banner ok" }>{msg}</div>
                })}
            </section>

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
