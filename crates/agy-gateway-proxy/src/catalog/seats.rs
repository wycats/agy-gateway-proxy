use super::GatewayModel;
use std::path::Path;
use tracing::warn;

const DEFAULT_SEATS_TEXT: &str = "\
google/gemini-*-neon
google/gemini-*-carbon
google/gemini-helium
anthropic/claude-opus-*
anthropic/claude-sonnet-*
anthropic/claude-fable-*
anthropic/claude-haiku-*
openai/gpt-*-astra
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffortSpec {
    pub suffix: &'static str,
    pub label: &'static str,
    pub thinking_budget: i64,
}

pub const EFFORT_LOW: EffortSpec = EffortSpec {
    suffix: "low",
    label: "Low",
    thinking_budget: 1024,
};
pub const EFFORT_MEDIUM: EffortSpec = EffortSpec {
    suffix: "medium",
    label: "Medium",
    thinking_budget: 4096,
};
pub const EFFORT_HIGH: EffortSpec = EffortSpec {
    suffix: "high",
    label: "High",
    thinking_budget: 16384,
};
pub const EFFORT_XHIGH: EffortSpec = EffortSpec {
    suffix: "xhigh",
    label: "XHigh",
    thinking_budget: 32768,
};
pub const EFFORT_MAX: EffortSpec = EffortSpec {
    suffix: "max",
    label: "Max",
    thinking_budget: 32768,
};

const EFFORT_SUFFIXES: &[&str] = &["xhigh", "medium", "high", "low", "max"];

pub fn effort_spec(name: &str) -> Option<EffortSpec> {
    match name {
        "low" => Some(EFFORT_LOW),
        "medium" => Some(EFFORT_MEDIUM),
        "high" => Some(EFFORT_HIGH),
        "xhigh" => Some(EFFORT_XHIGH),
        "max" => Some(EFFORT_MAX),
        _ => None,
    }
}

/// Split an Antigravity effort-suffixed model ID back into `(upstream_model, effort)`.
///
/// Only strips known effort suffixes (`-low`, `-medium`, `-high`, `-xhigh`, `-max`)
/// when the model ID looks like a namespaced gateway model (`provider/...`).
/// Never touches suffixes like `-fast`, `-lite`, or `-preview`.
pub fn split_effort_suffix(model_id: &str) -> (&str, Option<&'static str>) {
    if !model_id.contains('/') {
        return (model_id, None);
    }
    for &suffix in EFFORT_SUFFIXES {
        let needle = format!("-{suffix}");
        if let Some(base) = model_id.strip_suffix(&needle)
            && !base.ends_with('/')
            && !base.is_empty()
        {
            return (base, Some(suffix));
        }
    }
    (model_id, None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatSpec {
    pub pattern: String,
    pub efforts: Option<Vec<EffortSpec>>,
}

pub fn default_seats() -> Vec<SeatSpec> {
    parse_seats(DEFAULT_SEATS_TEXT)
}

pub fn parse_seats(text: &str) -> Vec<SeatSpec> {
    let mut seats = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(pattern) = parts.next() else {
            continue;
        };
        let efforts = parts.next().and_then(|spec| {
            let parsed: Vec<EffortSpec> = spec
                .split(',')
                .filter_map(|s| effort_spec(s.trim()))
                .collect();
            (!parsed.is_empty()).then_some(parsed)
        });
        seats.push(SeatSpec {
            pattern: pattern.to_string(),
            efforts,
        });
    }
    seats
}

pub fn read_seats_file(path: &Path) -> Option<Vec<SeatSpec>> {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let seats = parse_seats(&content);
            if seats.is_empty() {
                warn!(path = %path.display(), "models file had no seats; using defaults");
                None
            } else {
                Some(seats)
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to read models file; using defaults");
            None
        }
    }
}

/// Glob match supporting `*` wildcards (zero or more ASCII/UTF-8 bytes).
fn matches_glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn resolve_seat<'a>(seat: &SeatSpec, language: &[&'a GatewayModel]) -> Option<&'a GatewayModel> {
    if !seat.pattern.contains('*') {
        return language.iter().copied().find(|m| m.id == seat.pattern);
    }
    let allow_fast = seat.pattern.ends_with("-fast");
    language
        .iter()
        .copied()
        .filter(|m| {
            (allow_fast || m.fast_variant_of.is_none()) && matches_glob(&seat.pattern, &m.id)
        })
        .max_by(|a, b| {
            a.released
                .unwrap_or(0)
                .cmp(&b.released.unwrap_or(0))
                .then_with(|| a.id.cmp(&b.id))
        })
}
