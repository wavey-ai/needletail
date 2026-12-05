//! Typed client models and topology preset builders for the Wavey Cloud
//! control-plane API (`/v1/*`, served by `needletail-cloud` and proxied
//! same-origin by the orchestration Linode's Caddy instance).

use serde::{Deserialize, Serialize};

pub const MIN_PLAN: &str = "g6-dedicated-2";
pub const CONTRIBUTOR_PLAN: &str = "g6-dedicated-4";
pub const DEFAULT_CLOUD_UI_URL: &str = "https://app.wavey.io";

/// True when Mission Control should run as a public, read-only status page
/// (served on `status.*` or with `?status=1`), hiding all cloud mutation views.
pub fn is_status_page_mode(hostname: &str, search: &str) -> bool {
    let host = hostname.trim().to_ascii_lowercase();
    if host == "status.wavey.io" || host.starts_with("status.") {
        return true;
    }
    search
        .trim_start_matches('?')
        .split('&')
        .any(|kv| kv == "status=1" || kv == "status=true" || kv == "readonly=1")
}

/// Maps a Needletail Operations (Leptos) page slug to the equivalent Wavey
/// Cloud React dashboard URL.
pub fn cloud_ui_url_for_slug(base: &str, slug: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    let root = if trimmed.is_empty() {
        DEFAULT_CLOUD_UI_URL
    } else {
        trimmed
    };
    let path = match slug {
        "deploy" => "/deploy",
        "keys" => "/keys",
        "account" => "/settings",
        "streams" => "/streams",
        "nodes" => "/nodes",
        "performance" => "/metrics",
        "activity" => "/logs",
        _ => "/",
    };
    format!("{root}{path}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudPresetId {
    Starter,
    Transatlantic,
    Global,
}

impl CloudPresetId {
    pub const ALL: [Self; 3] = [Self::Starter, Self::Transatlantic, Self::Global];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starter => "starter",
            Self::Transatlantic => "transatlantic",
            Self::Global => "global",
        }
    }

    pub fn from_str_id(value: &str) -> Self {
        match value {
            "transatlantic" => Self::Transatlantic,
            "global" => Self::Global,
            _ => Self::Starter,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Starter => "Starter",
            Self::Transatlantic => "Transatlantic",
            Self::Global => "Global",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::Starter => "One region: 1 contributor, 2 forwarders, 2–4 edges",
            Self::Transatlantic => {
                "US East, West, North, South + London & Amsterdam: 2 forwarders, 1 edge each"
            }
            Self::Global => "London, Newark, Tokyo & Sydney: 2 forwarders, 2 edges each",
        }
    }
}

pub const SUPPORTED_REGIONS: [(&str, &str); 20] = [
    ("us-east", "Newark, NJ, US"),
    ("us-lax", "Los Angeles, CA, US"),
    ("us-ord", "Chicago, IL, US"),
    ("us-mia", "Miami, FL, US"),
    ("us-central", "Dallas, TX, US"),
    ("us-sea", "Seattle, WA, US"),
    ("us-west", "Fremont, CA, US"),
    ("ca-central", "Toronto, ON, CA"),
    ("gb-lon", "London, UK"),
    ("nl-ams", "Amsterdam, NL"),
    ("de-fra-2", "Frankfurt 2, DE"),
    ("fr-par", "Paris, FR"),
    ("se-sto", "Stockholm, SE"),
    ("it-mil", "Milan, IT"),
    ("es-mad", "Madrid, ES"),
    ("ap-northeast", "Tokyo, JP"),
    ("ap-southeast", "Sydney, AU"),
    ("ap-south", "Singapore, SG"),
    ("ap-west", "Mumbai, IN"),
    ("br-gru", "São Paulo, BR"),
];

pub fn plan_hourly_usd(plan: &str) -> f64 {
    match plan {
        "g6-dedicated-2" => 0.054,
        "g6-dedicated-4" => 0.108,
        "g6-dedicated-8" => 0.216,
        "g6-dedicated-16" => 0.432,
        "g6-dedicated-32" => 0.864,
        _ => 0.054,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ContributorSpec {
    pub region: String,
    pub plan: String,
    pub standby: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standby_region: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RegionCapacity {
    pub region: String,
    pub edges_min: u32,
    pub edges_max: u32,
    pub forwarders: u32,
    pub edge_plan: String,
    pub forwarder_plan: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CloudTopology {
    pub contributor: ContributorSpec,
    pub regions: Vec<RegionCapacity>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CloudCaps {
    pub max_nodes: u32,
    pub max_hourly_usd: f64,
}

pub fn preset_topology(preset: CloudPresetId, starter_region: Option<&str>) -> CloudTopology {
    match preset {
        CloudPresetId::Starter => {
            let region = starter_region.unwrap_or("us-east").to_owned();
            CloudTopology {
                contributor: ContributorSpec {
                    region: region.clone(),
                    plan: CONTRIBUTOR_PLAN.to_owned(),
                    standby: false,
                    standby_region: None,
                },
                regions: vec![RegionCapacity {
                    region,
                    edges_min: 2,
                    edges_max: 4,
                    forwarders: 2,
                    edge_plan: MIN_PLAN.to_owned(),
                    forwarder_plan: MIN_PLAN.to_owned(),
                }],
            }
        }
        CloudPresetId::Transatlantic => {
            let regions = ["us-east", "us-lax", "us-ord", "us-mia", "gb-lon", "nl-ams"];
            CloudTopology {
                contributor: ContributorSpec {
                    region: "us-east".to_owned(),
                    plan: CONTRIBUTOR_PLAN.to_owned(),
                    standby: false,
                    standby_region: None,
                },
                regions: regions
                    .iter()
                    .map(|r| RegionCapacity {
                        region: (*r).to_owned(),
                        edges_min: 1,
                        edges_max: 1,
                        forwarders: 2,
                        edge_plan: MIN_PLAN.to_owned(),
                        forwarder_plan: MIN_PLAN.to_owned(),
                    })
                    .collect(),
            }
        }
        CloudPresetId::Global => {
            let regions = ["gb-lon", "us-east", "ap-northeast", "ap-southeast"];
            CloudTopology {
                contributor: ContributorSpec {
                    region: "us-east".to_owned(),
                    plan: CONTRIBUTOR_PLAN.to_owned(),
                    standby: false,
                    standby_region: None,
                },
                regions: regions
                    .iter()
                    .map(|r| RegionCapacity {
                        region: (*r).to_owned(),
                        edges_min: 2,
                        edges_max: 2,
                        forwarders: 2,
                        edge_plan: MIN_PLAN.to_owned(),
                        forwarder_plan: MIN_PLAN.to_owned(),
                    })
                    .collect(),
            }
        }
    }
}

pub fn topology_node_count(t: &CloudTopology) -> (u32, u32) {
    let contributors = if t.contributor.standby { 2 } else { 1 };
    let mut min_nodes = contributors;
    let mut max_nodes = contributors;
    for r in &t.regions {
        min_nodes += r.forwarders + r.edges_min;
        max_nodes += r.forwarders + r.edges_max;
    }
    (min_nodes, max_nodes)
}

pub fn topology_hourly_usd(t: &CloudTopology) -> (f64, f64) {
    let contrib_cost =
        plan_hourly_usd(&t.contributor.plan) * if t.contributor.standby { 2.0 } else { 1.0 };
    let mut min_usd = contrib_cost;
    let mut max_usd = contrib_cost;
    for r in &t.regions {
        let f_cost = f64::from(r.forwarders) * plan_hourly_usd(&r.forwarder_plan);
        let e_unit = plan_hourly_usd(&r.edge_plan);
        min_usd += f_cost + f64::from(r.edges_min) * e_unit;
        max_usd += f_cost + f64::from(r.edges_max) * e_unit;
    }
    let round3 = |v: f64| (v * 1000.0).round() / 1000.0;
    (round3(min_usd), round3(max_usd))
}

pub fn recommended_caps(t: &CloudTopology) -> CloudCaps {
    let (_, max_nodes) = topology_node_count(t);
    let (_, max_usd) = topology_hourly_usd(t);
    let quarter_up = (max_usd * 4.0 - 1e-9).ceil() / 4.0;
    CloudCaps {
        max_nodes: max_nodes.max(40),
        max_hourly_usd: quarter_up.max(1.0),
    }
}

// ── Account & Auth ───────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudUser {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    pub is_admin: bool,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudOrg {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub plan: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OrgMembership {
    pub org: CloudOrg,
    pub role: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MeResponse {
    pub user: CloudUser,
    pub orgs: Vec<OrgMembership>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct MagicLinkRequestBody {
    pub email: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MagicLinkRequestResponse {
    pub ok: bool,
    pub expires_in_seconds: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct MagicLinkPollBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MagicLinkPollResponse {
    pub status: String,
    pub remaining_attempts: Option<u32>,
    pub message: Option<String>,
    pub user: Option<CloudUser>,
    pub orgs: Option<Vec<OrgMembership>>,
}

// ── Projects, Agents, Clouds ─────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ListEnvelope<T> {
    pub items: Vec<T>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudProject {
    pub id: String,
    pub org_id: String,
    pub name: String,
    pub slug: String,
    pub region_hint: Option<String>,
    pub url: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectCreateRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region_hint: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudAgent {
    pub id: String,
    pub org_id: String,
    pub name: String,
    pub kind: String,
    pub version: Option<String>,
    pub host: Option<String>,
    pub online: bool,
    pub last_seen_at: Option<String>,
    pub revoked_at: Option<String>,
    pub cloud_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudItem {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub kind: String,
    pub provider: String,
    pub status: String,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
    pub run_id: Option<String>,
    pub topology: CloudTopology,
    pub caps: CloudCaps,
    pub hourly_usd: f64,
    pub hourly_usd_min: f64,
    pub hourly_usd_max: f64,
    pub active_job_id: Option<String>,
    pub watchdog_deadline: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CloudCreateRequest {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub topology: CloudTopology,
    pub caps: CloudCaps,
}

#[derive(Clone, Debug, Serialize)]
pub struct CloudDeployRequest {
    /// `None` requests an indefinite production run on hosted clouds (serialized as `null`).
    pub watchdog_hours: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CloudScaleRequest {
    pub region: String,
    pub edges: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct CloudTeardownRequest {
    pub confirm: String,
}

// ── API Keys ─────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiKeyItem {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub created_by: String,
    pub created_at: String,
    pub revoked_at: Option<String>,
    pub last_used_at: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ApiKeyCreateRequest {
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiKeyCreateResponse {
    pub key: ApiKeyItem,
    pub secret: String,
}

// ── Billing ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BillingSubscriptionSummary {
    pub id: String,
    pub stripe_subscription_id: String,
    pub plan_id: String,
    pub status: String,
    pub current_period_end: Option<u64>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BillingInvoiceSummary {
    pub id: String,
    pub stripe_invoice_id: String,
    pub amount_due_cents: i64,
    pub currency: String,
    pub status: String,
    pub created_at: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BillingStatusResponse {
    pub org_id: String,
    pub plan: String,
    pub suspended: bool,
    pub grant_epoch: u64,
    pub max_egress_gb_per_month: Option<u64>,
    pub stripe_customer_id: Option<String>,
    pub subscription: Option<BillingSubscriptionSummary>,
    pub recent_invoices: Vec<BillingInvoiceSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BillingCheckoutRequest {
    pub plan_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BillingCheckoutResponse {
    pub session_id: String,
    pub url: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct BillingPortalRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BillingPortalResponse {
    pub url: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiErrorEnvelope {
    pub error: Option<ApiErrorBody>,
}

pub fn parse_api_error(status: u16, raw_body: &str) -> String {
    if let Ok(env) = serde_json::from_str::<ApiErrorEnvelope>(raw_body) {
        if let Some(err) = env.error {
            if !err.message.is_empty() {
                return format!("HTTP {status}: {}", err.message);
            }
        }
    }
    let trimmed = raw_body.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {trimmed}")
    }
}

pub fn api_url(base: &str, path: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        path.to_owned()
    } else {
        format!("{trimmed}{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_match_needletail_cloud_node_counts_and_prices() {
        let starter = preset_topology(CloudPresetId::Starter, Some("gb-lon"));
        assert_eq!(starter.contributor.region, "gb-lon");
        assert_eq!(topology_node_count(&starter), (5, 7));
        assert_eq!(topology_hourly_usd(&starter), (0.324, 0.432));

        let ta = preset_topology(CloudPresetId::Transatlantic, None);
        assert_eq!(ta.contributor.region, "us-east");
        assert_eq!(ta.regions.len(), 6);
        assert_eq!(topology_node_count(&ta), (19, 19));
        assert_eq!(topology_hourly_usd(&ta), (1.08, 1.08));
        assert_eq!(recommended_caps(&ta).max_hourly_usd, 1.25);

        let global = preset_topology(CloudPresetId::Global, None);
        assert_eq!(topology_node_count(&global), (17, 17));
        assert_eq!(topology_hourly_usd(&global), (0.972, 0.972));
    }

    #[test]
    fn parses_cloud_api_error_envelope_and_urls() {
        let msg = parse_api_error(
            409,
            r#"{"error":{"code":"cloud_busy","message":"cloud has an active deploy job"}}"#,
        );
        assert_eq!(msg, "HTTP 409: cloud has an active deploy job");
        assert_eq!(api_url("", "/v1/me"), "/v1/me");
        assert_eq!(
            api_url("https://api.wavey.io/", "/v1/me"),
            "https://api.wavey.io/v1/me"
        );
        assert_eq!(cloud_ui_url_for_slug("", "deploy"), "https://app.wavey.io/deploy");
        assert_eq!(cloud_ui_url_for_slug("http://localhost:5173/", "keys"), "http://localhost:5173/keys");
        assert_eq!(cloud_ui_url_for_slug("", "account"), "https://app.wavey.io/settings");
        assert_eq!(cloud_ui_url_for_slug("", "streams"), "https://app.wavey.io/streams");
        assert_eq!(cloud_ui_url_for_slug("", "nodes"), "https://app.wavey.io/nodes");
        assert_eq!(cloud_ui_url_for_slug("", "performance"), "https://app.wavey.io/metrics");
        assert_eq!(cloud_ui_url_for_slug("", "activity"), "https://app.wavey.io/logs");
        assert_eq!(cloud_ui_url_for_slug("", "overview"), "https://app.wavey.io/");
        assert!(is_status_page_mode("status.wavey.io", ""));
        assert!(is_status_page_mode("ops.wavey.io", "?status=1"));
        assert!(!is_status_page_mode("ops.wavey.io", ""));
    }

    #[test]
    fn deserializes_me_and_billing_status_payloads() {
        let me: MeResponse = serde_json::from_str(
            r#"{
              "user":{"id":"usr_1","email":"jamie@wavey.io","name":"Jamie","is_admin":true,"created_at":"2026-12-01T00:00:00Z"},
              "orgs":[{"org":{"id":"org_1","name":"Wavey","slug":"wavey","plan":"pro","created_at":"2026-12-01T00:00:00Z"},"role":"owner"}]
            }"#,
        )
        .expect("parse /v1/me");
        assert!(me.user.is_admin);
        assert_eq!(me.orgs[0].org.slug, "wavey");

        let billing: BillingStatusResponse = serde_json::from_str(
            r#"{
              "org_id":"org_1","plan":"pro","suspended":false,"grant_epoch":3,
              "max_egress_gb_per_month":500,"stripe_customer_id":"cus_123",
              "subscription":null,"recent_invoices":[]
            }"#,
        )
        .expect("parse /v1/billing/status");
        assert_eq!(billing.grant_epoch, 3);
        assert_eq!(billing.max_egress_gb_per_month, Some(500));
    }
}
