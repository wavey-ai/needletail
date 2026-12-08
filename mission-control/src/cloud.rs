//! Typed client models and topology preset builders for the Wavey Cloud
//! control-plane API (`/v1/*`, served by `needletail-cloud` and proxied
//! same-origin by the orchestration Linode's Caddy instance).

use serde::{Deserialize, Serialize};

pub const MIN_PLAN: &str = "g6-dedicated-2";
pub const CONTRIBUTOR_PLAN: &str = "g6-dedicated-4";
pub const VPU_HOURLY_USD: f64 = 0.42;
pub const DEFAULT_CLOUD_UI_URL: &str = "https://wavey.io/app";
pub const DEFAULT_API_URL: &str = "https://wavey.io";
pub const DEFAULT_OPS_URL: &str = "https://wavey.io/ops";
pub const DEFAULT_STATUS_URL: &str = "https://wavey.io/status";

/// Which Wavey web surface the unified Leptos bundle is serving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppSurface {
    /// `wavey.io/ops`: consolidated metrics, uptime, cloud overview, maps, and fleet ops.
    Ops,
    /// `wavey.io/status`: public read-only uptime and live mesh status.
    Status,
    /// `wavey.io/app`: slim customer app for signups, API keys, private cloud provisioning, and billing.
    CustomerApp,
}

/// Detects whether this bundle should run as Ops, public Status, or the slim Customer App.
/// Prefers path prefixes (`/ops`, `/status`, `/app`) on `wavey.io`, with query and
/// legacy subdomain fallbacks during transition.
pub fn detect_app_surface(hostname: &str, pathname: &str, search: &str) -> AppSurface {
    let params = search.trim_start_matches('?');
    for kv in params.split('&') {
        match kv {
            "status=1" | "status=true" | "readonly=1" | "mode=status" => {
                return AppSurface::Status;
            }
            "app=1" | "app=true" | "mode=app" | "mode=customer" => {
                return AppSurface::CustomerApp;
            }
            "ops=1" | "mode=ops" => {
                return AppSurface::Ops;
            }
            _ => {}
        }
    }
    let path = pathname.trim();
    if path == "/status" || path.starts_with("/status/") {
        return AppSurface::Status;
    }
    if path == "/app" || path.starts_with("/app/") {
        return AppSurface::CustomerApp;
    }
    if path == "/ops" || path.starts_with("/ops/") {
        return AppSurface::Ops;
    }
    let host = hostname.trim().to_ascii_lowercase();
    if host == "status.wavey.io" || host.starts_with("status.") {
        return AppSurface::Status;
    }
    if host == "app.wavey.io" || host.starts_with("app.") {
        return AppSurface::CustomerApp;
    }
    AppSurface::Ops
}

/// True when Mission Control should run as a public, read-only status page
/// (served on `/status`, `status.*`, or with `?status=1`), hiding all cloud mutation views.
pub fn is_status_page_mode(hostname: &str, pathname: &str, search: &str) -> bool {
    detect_app_surface(hostname, pathname, search) == AppSurface::Status
}

/// Strips an optional `/app` mount prefix so both `/app/deploy` and `/deploy` match identically.
fn strip_customer_prefix(pathname: &str) -> &str {
    let trimmed = pathname.trim_matches('/');
    if trimmed == "app" {
        ""
    } else if let Some(rest) = trimmed.strip_prefix("app/") {
        rest.trim_matches('/')
    } else {
        trimmed
    }
}

/// Tabs in the slim customer-facing `wavey.io/app` surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CustomerTab {
    #[default]
    Keys,
    Deploy,
    Account,
}

impl CustomerTab {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Keys => "keys",
            Self::Deploy => "deploy",
            Self::Account => "account",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Keys => "API keys",
            Self::Deploy => "Private clouds",
            Self::Account => "Account & billing",
        }
    }
}

/// Resolves a `wavey.io/app` pathname + hash into a customer tab.
pub fn customer_tab_from_location(pathname: &str, hash: &str) -> CustomerTab {
    let h = hash.trim_start_matches('#').trim_matches('/');
    match h {
        "deploy" | "clouds" | "clouds/new" => return CustomerTab::Deploy,
        "account" | "settings" | "billing" => return CustomerTab::Account,
        "keys" | "webhooks" => return CustomerTab::Keys,
        _ => {}
    }
    let p = strip_customer_prefix(pathname);
    if p == "deploy" || p == "clouds" || p.starts_with("clouds/") || p == "deployments" || p.starts_with("deployments/") {
        CustomerTab::Deploy
    } else if p == "settings" || p == "account" || p == "billing" || p == "usage" {
        CustomerTab::Account
    } else {
        CustomerTab::Keys
    }
}

/// If a visitor opens an ops/telemetry route under `/app/...`, return the
/// canonical Leptos Ops URL (`wavey.io/ops/#...`) they should use instead.
pub fn ops_redirect_for_customer_path(pathname: &str, ops_base: &str) -> Option<String> {
    let p = strip_customer_prefix(pathname);
    let hash = if p == "metrics" {
        "performance"
    } else if p == "nodes" {
        "nodes"
    } else if p == "logs" {
        "activity"
    } else if p == "streams" || p.starts_with("streams/") || p == "listeners" {
        "streams"
    } else if p == "capacity" || p == "uptime" || p == "map" || p == "network" {
        "overview"
    } else {
        return None;
    };
    let root = ops_base.trim().trim_end_matches('/');
    let base = if root.is_empty() { DEFAULT_OPS_URL } else { root };
    Some(format!("{base}/#{hash}"))
}

/// Returns `(latitude, longitude, city_label)` for any supported Linode region.
pub fn region_coordinates(region_id: &str) -> Option<(f64, f64, &'static str)> {
    Some(match region_id {
        "us-east" => (40.7357, -74.1724, "Newark"),
        "us-lax" => (34.0522, -118.2437, "Los Angeles"),
        "us-ord" => (41.8781, -87.6298, "Chicago"),
        "us-mia" => (25.7617, -80.1918, "Miami"),
        "us-central" => (32.7767, -96.7970, "Dallas"),
        "us-sea" => (47.6062, -122.3321, "Seattle"),
        "us-west" => (37.5485, -121.9886, "Fremont"),
        "ca-central" => (43.6532, -79.3832, "Toronto"),
        "gb-lon" => (51.5072, -0.1276, "London"),
        "nl-ams" => (52.3676, 4.9041, "Amsterdam"),
        "de-fra-2" => (50.1109, 8.6821, "Frankfurt"),
        "fr-par" => (48.8566, 2.3522, "Paris"),
        "se-sto" => (59.3293, 18.0686, "Stockholm"),
        "it-mil" => (45.4642, 9.1900, "Milan"),
        "es-mad" => (40.4168, -3.7038, "Madrid"),
        "ap-northeast" => (35.6762, 139.6503, "Tokyo"),
        "ap-southeast" => (-33.8688, 151.2093, "Sydney"),
        "ap-south" => (1.3521, 103.8198, "Singapore"),
        "ap-west" => (19.0760, 72.8777, "Mumbai"),
        "br-gru" => (-23.5505, -46.6333, "São Paulo"),
        _ => return None,
    })
}

/// Projects `(lat, lon)` onto equirectangular percentage coordinates `(left%, top%)`.
pub fn project_region_percent(lat: f64, lon: f64) -> (f64, f64) {
    let left = ((lon + 180.0) / 360.0 * 100.0).clamp(2.0, 98.0);
    let top = ((90.0 - lat) / 180.0 * 100.0).clamp(5.0, 95.0);
    (left, top)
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
    UkEu,
    Transatlantic,
    Global,
    Global11,
    StudioVpu,
}

impl CloudPresetId {
    pub const ALL: [Self; 6] = [
        Self::Starter,
        Self::UkEu,
        Self::Transatlantic,
        Self::Global,
        Self::Global11,
        Self::StudioVpu,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starter => "starter",
            Self::UkEu => "uk-eu",
            Self::Transatlantic => "transatlantic",
            Self::Global => "global",
            Self::Global11 => "global-11",
            Self::StudioVpu => "studio-vpu",
        }
    }

    pub fn from_str_id(value: &str) -> Self {
        match value {
            "uk-eu" => Self::UkEu,
            "transatlantic" => Self::Transatlantic,
            "global" => Self::Global,
            "global-11" => Self::Global11,
            "studio-vpu" => Self::StudioVpu,
            _ => Self::Starter,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Starter => "Starter",
            Self::UkEu => "UK + EU Core",
            Self::Transatlantic => "Transatlantic",
            Self::Global => "Global 4-Continent",
            Self::Global11 => "Full 11-Region Global 4K",
            Self::StudioVpu => "Transatlantic + VPU",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Starter => "1 PoP · Lab",
            Self::UkEu => "3 PoPs · EMEA",
            Self::Transatlantic => "6 PoPs · US + EU",
            Self::Global => "4 PoPs · 2e/PoP",
            Self::Global11 => "11 PoPs · Verified 4K60",
            Self::StudioVpu => "4 PoPs · Quadra VPU",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::Starter => "One region: 1 contributor, 2 forwarders, 2–4 edges",
            Self::UkEu => "London origin + Amsterdam & Frankfurt: 2 forwarders, 1–4 edges each",
            Self::Transatlantic => {
                "US East, West, North, South + London & Amsterdam: 2 forwarders, 1 edge each"
            }
            Self::Global => "London, Newark, Tokyo & Sydney: 2 forwarders, 2 edges each",
            Self::Global11 => {
                "All 11 verified PoPs (US×4, EU×2, BR, APAC×4) with 8-vCPU origin forwarders"
            }
            Self::StudioVpu => {
                "Newark, London, Chicago & Amsterdam with NETINT Quadra hardware ABR transcode"
            }
        }
    }
}

pub const DEDICATED_PLANS: [(&str, &str); 5] = [
    ("g6-dedicated-2", "2 vCPU · 4 GB ($0.054/h)"),
    ("g6-dedicated-4", "4 vCPU · 8 GB ($0.108/h)"),
    ("g6-dedicated-8", "8 vCPU · 16 GB ($0.216/h)"),
    ("g6-dedicated-16", "16 vCPU · 32 GB ($0.432/h)"),
    ("g6-dedicated-32", "32 vCPU · 64 GB ($0.864/h)"),
];

pub const CONTRIBUTOR_PLANS: [(&str, &str); 4] = [
    ("g6-dedicated-4", "4 vCPU · 8 GB ($0.108/h)"),
    ("g6-dedicated-8", "8 vCPU · 16 GB ($0.216/h)"),
    ("g6-dedicated-16", "16 vCPU · 32 GB ($0.432/h)"),
    ("g6-dedicated-32", "32 vCPU · 64 GB ($0.864/h)"),
];

pub const REGION_GROUPS: [(&str, &[&str]); 3] = [
    (
        "Americas",
        &[
            "us-east",
            "us-lax",
            "us-ord",
            "us-mia",
            "us-central",
            "us-sea",
            "us-west",
            "ca-central",
            "br-gru",
        ],
    ),
    (
        "Europe",
        &[
            "gb-lon",
            "nl-ams",
            "de-fra-2",
            "fr-par",
            "se-sto",
            "it-mil",
            "es-mad",
        ],
    ),
    (
        "Asia-Pacific",
        &["ap-northeast", "ap-south", "ap-southeast", "ap-west"],
    ),
];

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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transcode: bool,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transcode: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CloudTopology {
    pub contributor: ContributorSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcode_regions: Vec<String>,
    pub regions: Vec<RegionCapacity>,
}

/// Returns all unique contributor origin regions for a cloud topology
/// (the primary contributor region plus any regional VPU `transcode_regions`
/// or regions with `transcode == true`).
pub fn cloud_contributor_origins(topology: &CloudTopology) -> Vec<String> {
    let mut origins = Vec::new();
    let primary = topology.contributor.region.trim();
    if !primary.is_empty() {
        origins.push(primary.to_owned());
    }
    for region in &topology.transcode_regions {
        let r = region.trim();
        if !r.is_empty() && !origins.iter().any(|o| o == r) {
            origins.push(r.to_owned());
        }
    }
    for reg in &topology.regions {
        if reg.transcode && !reg.paused {
            let r = reg.region.trim();
            if !r.is_empty() && !origins.iter().any(|o| o == r) {
                origins.push(r.to_owned());
            }
        }
    }
    origins
}

pub fn default_region_capacity(region: &str) -> RegionCapacity {
    RegionCapacity {
        region: region.to_owned(),
        edges_min: 1,
        edges_max: 4,
        forwarders: 2,
        edge_plan: MIN_PLAN.to_owned(),
        forwarder_plan: MIN_PLAN.to_owned(),
        paused: false,
        transcode: false,
    }
}

/// Toggles a region in/out of a custom deployment topology.
/// Refuses to remove the contributor origin region so the topology stays valid.
pub fn topology_toggle_region(topo: &mut CloudTopology, region: &str) -> bool {
    if let Some(idx) = topo.regions.iter().position(|r| r.region == region) {
        if topo.contributor.region == region || topo.regions.len() <= 1 {
            return false;
        }
        topo.regions.remove(idx);
        topo.transcode_regions.retain(|r| r != region);
        true
    } else {
        topo.regions.push(default_region_capacity(region));
        true
    }
}

/// Sets the contributor origin region and ensures that region is present in `topo.regions`.
pub fn topology_set_origin(topo: &mut CloudTopology, region: &str) {
    topo.contributor.region = region.to_owned();
    if !topo.regions.iter().any(|r| r.region == region) {
        topo.regions.insert(0, default_region_capacity(region));
    }
}

/// Normalizes user input into a valid Wavey Cloud name (`[a-z0-9._-]`, 1..63).
pub fn sanitize_cloud_name(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || matches!(lower, '.' | '_' | '-') {
            out.push(lower);
            last_dash = lower == '-';
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 63 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}

pub fn region_hourly_usd(r: &RegionCapacity, origin_region: &str) -> (f64, f64) {
    if r.paused {
        return (0.0, 0.0);
    }
    let f_cost = f64::from(r.forwarders) * plan_hourly_usd(&r.forwarder_plan);
    let e_unit = plan_hourly_usd(&r.edge_plan);
    let vpu = if r.transcode && r.region != origin_region {
        VPU_HOURLY_USD
    } else {
        0.0
    };
    let round3 = |v: f64| (v * 1000.0).round() / 1000.0;
    (
        round3(f_cost + f64::from(r.edges_min) * e_unit + vpu),
        round3(f_cost + f64::from(r.edges_max) * e_unit + vpu),
    )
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
                    transcode: false,
                },
                transcode_regions: Vec::new(),
                regions: vec![RegionCapacity {
                    region,
                    edges_min: 2,
                    edges_max: 4,
                    forwarders: 2,
                    edge_plan: MIN_PLAN.to_owned(),
                    forwarder_plan: MIN_PLAN.to_owned(),
                    paused: false,
                    transcode: false,
                }],
            }
        }
        CloudPresetId::UkEu => {
            let regions = ["gb-lon", "nl-ams", "de-fra-2"];
            CloudTopology {
                contributor: ContributorSpec {
                    region: "gb-lon".to_owned(),
                    plan: CONTRIBUTOR_PLAN.to_owned(),
                    standby: false,
                    standby_region: None,
                    transcode: false,
                },
                transcode_regions: Vec::new(),
                regions: regions
                    .iter()
                    .map(|r| RegionCapacity {
                        region: (*r).to_owned(),
                        edges_min: 1,
                        edges_max: 4,
                        forwarders: 2,
                        edge_plan: MIN_PLAN.to_owned(),
                        forwarder_plan: MIN_PLAN.to_owned(),
                        paused: false,
                        transcode: false,
                    })
                    .collect(),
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
                    transcode: false,
                },
                transcode_regions: Vec::new(),
                regions: regions
                    .iter()
                    .map(|r| RegionCapacity {
                        region: (*r).to_owned(),
                        edges_min: 1,
                        edges_max: 1,
                        forwarders: 2,
                        edge_plan: MIN_PLAN.to_owned(),
                        forwarder_plan: MIN_PLAN.to_owned(),
                        paused: false,
                        transcode: false,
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
                    transcode: false,
                },
                transcode_regions: Vec::new(),
                regions: regions
                    .iter()
                    .map(|r| RegionCapacity {
                        region: (*r).to_owned(),
                        edges_min: 2,
                        edges_max: 2,
                        forwarders: 2,
                        edge_plan: MIN_PLAN.to_owned(),
                        forwarder_plan: MIN_PLAN.to_owned(),
                        paused: false,
                        transcode: false,
                    })
                    .collect(),
            }
        }
        CloudPresetId::Global11 => {
            let regions = [
                "us-east",
                "us-lax",
                "us-ord",
                "us-mia",
                "gb-lon",
                "nl-ams",
                "br-gru",
                "ap-northeast",
                "ap-south",
                "ap-southeast",
                "ap-west",
            ];
            CloudTopology {
                contributor: ContributorSpec {
                    region: "us-east".to_owned(),
                    plan: CONTRIBUTOR_PLAN.to_owned(),
                    standby: false,
                    standby_region: None,
                    transcode: false,
                },
                transcode_regions: Vec::new(),
                regions: regions
                    .iter()
                    .map(|r| RegionCapacity {
                        region: (*r).to_owned(),
                        edges_min: 1,
                        edges_max: 2,
                        forwarders: 2,
                        edge_plan: MIN_PLAN.to_owned(),
                        forwarder_plan: if *r == "us-east" {
                            "g6-dedicated-8".to_owned()
                        } else {
                            MIN_PLAN.to_owned()
                        },
                        paused: false,
                        transcode: false,
                    })
                    .collect(),
            }
        }
        CloudPresetId::StudioVpu => {
            let regions = [
                ("us-east", true),
                ("gb-lon", true),
                ("us-ord", true),
                ("nl-ams", false),
            ];
            CloudTopology {
                contributor: ContributorSpec {
                    region: "us-east".to_owned(),
                    plan: CONTRIBUTOR_PLAN.to_owned(),
                    standby: false,
                    standby_region: None,
                    transcode: true,
                },
                transcode_regions: vec![
                    "gb-lon".to_owned(),
                    "us-east".to_owned(),
                    "us-ord".to_owned(),
                ],
                regions: regions
                    .iter()
                    .map(|(r, vpu)| RegionCapacity {
                        region: (*r).to_owned(),
                        edges_min: 1,
                        edges_max: 4,
                        forwarders: 2,
                        edge_plan: MIN_PLAN.to_owned(),
                        forwarder_plan: MIN_PLAN.to_owned(),
                        paused: false,
                        transcode: *vpu,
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
        if r.paused {
            continue;
        }
        let regional_vpu = if r.transcode && r.region != t.contributor.region {
            1
        } else {
            0
        };
        min_nodes += r.forwarders + r.edges_min + regional_vpu;
        max_nodes += r.forwarders + r.edges_max + regional_vpu;
    }
    (min_nodes, max_nodes)
}

pub fn topology_hourly_usd(t: &CloudTopology) -> (f64, f64) {
    let primary_in_region_vpu = t
        .regions
        .iter()
        .any(|r| !r.paused && r.region == t.contributor.region && r.transcode);
    let primary_cost = if t.contributor.transcode || primary_in_region_vpu {
        VPU_HOURLY_USD
    } else {
        plan_hourly_usd(&t.contributor.plan)
    };
    let standby_cost = if t.contributor.standby {
        if t.contributor.transcode {
            VPU_HOURLY_USD
        } else {
            plan_hourly_usd(&t.contributor.plan)
        }
    } else {
        0.0
    };
    let mut min_usd = primary_cost + standby_cost;
    let mut max_usd = primary_cost + standby_cost;
    for r in &t.regions {
        if r.paused {
            continue;
        }
        let f_cost = f64::from(r.forwarders) * plan_hourly_usd(&r.forwarder_plan);
        let e_unit = plan_hourly_usd(&r.edge_plan);
        let regional_vpu = if r.transcode && r.region != t.contributor.region {
            VPU_HOURLY_USD
        } else {
            0.0
        };
        min_usd += f_cost + f64::from(r.edges_min) * e_unit + regional_vpu;
        max_usd += f_cost + f64::from(r.edges_max) * e_unit + regional_vpu;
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
pub struct SignupRequest {
    pub invite_code: String,
    pub email: String,
    pub password: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_name: Option<String>,
    pub turnstile_token: String,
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

#[derive(Clone, Debug, Serialize)]
pub struct MagicLinkConsumeBody {
    pub token: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MagicLinkConsumeResponse {
    pub ok: bool,
    pub same_browser: bool,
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
    pub linode_connection_id: Option<String>,
    pub run_id: Option<String>,
    pub topology: CloudTopology,
    pub caps: CloudCaps,
    pub hourly_usd: f64,
    pub hourly_usd_min: f64,
    pub hourly_usd_max: f64,
    pub active_job_id: Option<String>,
    pub watchdog_deadline: Option<String>,
    pub paused_regions: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CloudRegionPowerRequest {
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct HostCpuStats {
    pub cores: u32,
    pub total_pct: f64,
    pub user_pct: f64,
    pub system_pct: f64,
    pub iowait_pct: f64,
    pub load_1m: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct HostMemoryStats {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub used_pct: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct HostNetworkStats {
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_drops_total: u64,
    pub tx_drops_total: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct KernelUdpStats {
    pub in_errors: u64,
    pub rcvbuf_errors: u64,
    pub sndbuf_errors: u64,
    pub softnet_dropped: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct HostDiskStats {
    pub root_used_pct: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct HostStatsSnapshot {
    pub cpu: HostCpuStats,
    pub memory: HostMemoryStats,
    pub network: HostNetworkStats,
    pub udp: KernelUdpStats,
    pub disk: HostDiskStats,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct NetintVpuStats {
    pub present: bool,
    pub device: String,
    pub temp_c: f64,
    pub power_mw: f64,
    pub decoder_load_pct: f64,
    pub encoder_load_pct: f64,
    pub scaler_load_pct: f64,
    pub mem_pct: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct NodeDetailedStats {
    pub host: Option<HostStatsSnapshot>,
    pub vpu: Option<NetintVpuStats>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudNodeStatsEntry {
    pub name: String,
    pub role: String,
    pub region: String,
    pub site: String,
    pub plan: String,
    pub ipv4: Option<String>,
    pub state: String,
    pub source: String,
    pub probe_ms: Option<u64>,
    pub error: Option<String>,
    pub stats: Option<NodeDetailedStats>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudNodesStatsResponse {
    pub cloud_id: String,
    pub sampled_at: String,
    pub live_probed: bool,
    pub items: Vec<CloudNodeStatsEntry>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ManagedAgent {
    pub id: String,
    pub name: String,
    pub public_key: String,
    pub key_id: String,
    pub online: bool,
    pub last_seen_at: Option<String>,
    pub max_watchdog_hours: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LinodeConnection {
    pub id: String,
    pub org_id: String,
    pub label: String,
    pub agent_id: String,
    pub agent_name: Option<String>,
    pub key_id: String,
    pub status: String,
    pub account_label: Option<String>,
    pub verify_error: Option<String>,
    pub verified_at: Option<String>,
    pub spend_cap_usd: f64,
    pub max_hourly_usd: f64,
    pub cloud_ids: Vec<String>,
    pub usable: bool,
    pub unusable_reason: Option<String>,
    pub revoked_at: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LinodeConnectionCreateRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    pub label: String,
    pub agent_id: String,
    pub key_id: String,
    pub sealed: String,
    pub spend_cap_usd: f64,
    pub max_hourly_usd: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CloudCreateRequest {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linode_connection_id: Option<String>,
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

#[derive(Clone, Debug, Serialize)]
pub struct CloudCapacityPutRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contributor: Option<ContributorSpec>,
    pub regions: Vec<RegionCapacity>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CloudUpdateRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caps: Option<CloudCaps>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct JobProgress {
    pub step: String,
    pub message: String,
    pub pct: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CloudJobItem {
    pub id: String,
    pub cloud_id: String,
    pub cloud_name: Option<String>,
    pub kind: String,
    pub status: String,
    pub progress: Option<JobProgress>,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub error: Option<String>,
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

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CliTokenItem {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub expires_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CliTokenCreateRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_days: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CliTokenCreateResponse {
    pub id: String,
    pub name: String,
    pub token: String,
    pub expires_at: String,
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

        let uk_eu = preset_topology(CloudPresetId::UkEu, None);
        assert_eq!(uk_eu.contributor.region, "gb-lon");
        assert_eq!(uk_eu.regions.len(), 3);
        assert_eq!(topology_node_count(&uk_eu), (10, 19));

        let g11 = preset_topology(CloudPresetId::Global11, None);
        assert_eq!(g11.regions.len(), 11);
        assert_eq!(topology_node_count(&g11), (34, 45));
        assert_eq!(topology_hourly_usd(&g11).0, 2.214);

        let vpu = preset_topology(CloudPresetId::StudioVpu, None);
        assert_eq!(vpu.regions.len(), 4);
        assert_eq!(topology_node_count(&vpu), (15, 27));
        assert_eq!(topology_hourly_usd(&vpu).0, 1.908);
    }

    #[test]
    fn custom_designer_helpers_keep_origin_valid_and_sanitize_names() {
        let mut topo = preset_topology(CloudPresetId::Starter, Some("gb-lon"));
        assert!(!topology_toggle_region(&mut topo, "gb-lon"));
        assert!(topology_toggle_region(&mut topo, "de-fra-2"));
        assert_eq!(topo.regions.len(), 2);
        topology_set_origin(&mut topo, "ap-northeast");
        assert_eq!(topo.contributor.region, "ap-northeast");
        assert!(topo.regions.iter().any(|r| r.region == "ap-northeast"));
        assert!(topology_toggle_region(&mut topo, "gb-lon"));
        assert!(!topo.regions.iter().any(|r| r.region == "gb-lon"));
        assert_eq!(sanitize_cloud_name(" My Global 4K!! "), "my-global-4k");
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
            api_url("https://wavey.io/", "/v1/me"),
            "https://wavey.io/v1/me"
        );
        assert_eq!(cloud_ui_url_for_slug("", "deploy"), "https://wavey.io/app/deploy");
        assert_eq!(cloud_ui_url_for_slug("http://localhost:5173/app/", "keys"), "http://localhost:5173/app/keys");
        assert_eq!(cloud_ui_url_for_slug("", "account"), "https://wavey.io/app/settings");
        assert_eq!(cloud_ui_url_for_slug("", "streams"), "https://wavey.io/app/streams");
        assert_eq!(cloud_ui_url_for_slug("", "nodes"), "https://wavey.io/app/nodes");
        assert_eq!(cloud_ui_url_for_slug("", "performance"), "https://wavey.io/app/metrics");
        assert_eq!(cloud_ui_url_for_slug("", "activity"), "https://wavey.io/app/logs");
        assert_eq!(cloud_ui_url_for_slug("", "overview"), "https://wavey.io/app/");
        assert!(is_status_page_mode("wavey.io", "/status", ""));
        assert!(is_status_page_mode("status.wavey.io", "/", ""));
        assert!(is_status_page_mode("wavey.io", "/ops", "?status=1"));
        assert!(!is_status_page_mode("wavey.io", "/ops", ""));
        assert_eq!(detect_app_surface("wavey.io", "/app", ""), AppSurface::CustomerApp);
        assert_eq!(detect_app_surface("wavey.io", "/app/keys", ""), AppSurface::CustomerApp);
        assert_eq!(detect_app_surface("wavey.io", "/ops", ""), AppSurface::Ops);
        assert_eq!(detect_app_surface("wavey.io", "/status", ""), AppSurface::Status);
        assert_eq!(detect_app_surface("app.wavey.io", "/", ""), AppSurface::CustomerApp);
        assert_eq!(detect_app_surface("localhost", "/", "?mode=app"), AppSurface::CustomerApp);
        assert_eq!(detect_app_surface("ops.wavey.io", "/", ""), AppSurface::Ops);
        assert_eq!(detect_app_surface("status.wavey.io", "/", ""), AppSurface::Status);
        assert_eq!(customer_tab_from_location("/app/deploy", ""), CustomerTab::Deploy);
        assert_eq!(customer_tab_from_location("/app/clouds/new", ""), CustomerTab::Deploy);
        assert_eq!(customer_tab_from_location("/app/keys", ""), CustomerTab::Keys);
        assert_eq!(customer_tab_from_location("/app/settings", ""), CustomerTab::Account);
        assert_eq!(customer_tab_from_location("/app", "#deploy"), CustomerTab::Deploy);
        assert_eq!(
            ops_redirect_for_customer_path("/app/metrics", ""),
            Some("https://wavey.io/ops/#performance".to_owned())
        );
        assert_eq!(
            ops_redirect_for_customer_path("/nodes", ""),
            Some("https://wavey.io/ops/#nodes".to_owned())
        );
        assert_eq!(
            ops_redirect_for_customer_path("/app/network", ""),
            Some("https://wavey.io/ops/#overview".to_owned())
        );
        assert_eq!(ops_redirect_for_customer_path("/app/keys", ""), None);
        let (lat, lon, city) = region_coordinates("gb-lon").expect("gb-lon coords");
        assert_eq!(city, "London");
        let (left, top) = project_region_percent(lat, lon);
        assert!(left > 45.0 && left < 55.0 && top > 15.0 && top < 35.0);
        let multi = CloudTopology {
            contributor: ContributorSpec {
                region: "us-east".to_owned(),
                plan: "g6-dedicated-4".to_owned(),
                standby: false,
                standby_region: None,
                transcode: false,
            },
            transcode_regions: vec!["gb-lon".to_owned(), "us-ord".to_owned(), "us-east".to_owned()],
            regions: vec![],
        };
        assert_eq!(
            cloud_contributor_origins(&multi),
            vec!["us-east".to_owned(), "gb-lon".to_owned(), "us-ord".to_owned()]
        );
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
