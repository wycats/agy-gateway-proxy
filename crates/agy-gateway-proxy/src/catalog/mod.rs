mod seats;
mod store;

pub use seats::split_effort_suffix;
pub use store::CatalogStore;

use seats::{
    EFFORT_HIGH, EFFORT_LOW, EFFORT_MAX, EFFORT_MEDIUM, EFFORT_XHIGH, EffortSpec, SeatSpec,
    default_seats, effort_spec, resolve_seat,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const MAX_CUSTOM_MODELS: usize = 32;

#[derive(Debug, Clone, Deserialize)]
pub struct GatewayModelsResponse {
    #[serde(default)]
    pub data: Vec<GatewayModel>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReasoningOption {
    #[serde(rename = "type", default)]
    pub option_type: String,
    #[serde(default)]
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GatewayPricing {
    #[serde(default)]
    pub input: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GatewayModel {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub owned_by: Option<String>,
    #[serde(rename = "type", default)]
    pub model_type: Option<String>,
    #[serde(default)]
    pub released: Option<u64>,
    #[serde(default)]
    pub fast_variant_of: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub reasoning_options: Vec<ReasoningOption>,
    #[serde(default)]
    pub pricing: Option<GatewayPricing>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgyCatalog {
    pub default_model_id: String,
    pub tiers: AgyTiers,
    pub list: Vec<AgyModelEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgyTiers {
    pub flash_lite: Vec<String>,
    pub flash: Vec<String>,
    pub pro: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgyModelEntry {
    pub model_id: String,
    pub display_name: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_thought_circulation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_video: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_pdf: Option<bool>,
}

pub struct CatalogBuildResult {
    pub catalog: AgyCatalog,
    pub unmatched_seats: Vec<String>,
    pub dropped_seats: Vec<String>,
}

fn derive_efforts(raw: &GatewayModel, override_efforts: Option<&[EffortSpec]>) -> Vec<EffortSpec> {
    if let Some(efforts) = override_efforts {
        return efforts.to_vec();
    }
    let advertised: HashSet<&str> = raw
        .reasoning_options
        .iter()
        .find(|o| o.option_type == "effort")
        .map(|o| o.values.iter().map(String::as_str).collect())
        .unwrap_or_default();

    if !advertised.is_empty() {
        let mut out = Vec::with_capacity(4);
        for level in ["low", "medium", "high"] {
            if advertised.contains(level)
                && let Some(spec) = effort_spec(level)
            {
                out.push(spec);
            }
        }
        if advertised.contains("max") {
            out.push(EFFORT_MAX);
        } else if advertised.contains("xhigh") {
            out.push(EFFORT_XHIGH);
        }
        if !out.is_empty() {
            return out;
        }
    }

    if raw.tags.iter().any(|t| t == "reasoning") {
        vec![EFFORT_LOW, EFFORT_MEDIUM, EFFORT_HIGH]
    } else {
        Vec::new()
    }
}

fn model_provider(raw: &GatewayModel) -> &str {
    raw.id
        .split_once('/')
        .map(|(chef, _)| chef)
        .or(raw.owned_by.as_deref())
        .unwrap_or("google")
}

fn clean_base_name(raw_name: Option<&str>, fallback_id: &str) -> String {
    let base = raw_name.unwrap_or(fallback_id).trim();
    base.replace(" (Fast)", " Fast")
        .replace("(Fast)", "Fast")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// Antigravity omits PNG/PDF tool results on custom `provider: "openai"` (and non-Gemini
// `"google"`) entries, even on `wireProtocol: "genai"` with `supportsImages`/`supportsPdf`.
// Using Antigravity's `"anthropic"` capability profile for non-Google multimodal models
// enables native multimodal tool results and thought circulation while routing still uses `model_id`.
fn agy_catalog_provider(chef: &str, supports_media: bool) -> &str {
    if chef != "google" && supports_media {
        "anthropic"
    } else {
        chef
    }
}

fn build_entries_for_model(raw: &GatewayModel, efforts: &[EffortSpec]) -> Vec<AgyModelEntry> {
    let chef = model_provider(raw);
    let tags: HashSet<&str> = raw.tags.iter().map(String::as_str).collect();
    let base_name = clean_base_name(raw.name.as_deref(), &raw.id);
    let max_output_cap = if chef == "google" {
        65_536
    } else {
        128_000
    };
    let max_output_tokens = raw
        .max_tokens
        .filter(|&n| n > 0)
        .map(|n| n.min(max_output_cap));
    let max_tokens = raw.context_window.filter(|&n| n > 0);
    // Per Antigravity Enterprise Gateway docs: set true for non-Gemini models behind
    // a gateway; leave unset for Gemini models.
    let thought_circulation = (chef != "google").then_some(true);
    let supports_images = tags.contains("vision").then_some(true);
    let supports_video = tags.contains("video-input").then_some(true);
    let supports_pdf = tags.contains("file-input").then_some(true);
    let provider = agy_catalog_provider(chef, supports_images.is_some() || supports_pdf.is_some());

    if efforts.is_empty() {
        return vec![AgyModelEntry {
            model_id: raw.id.clone(),
            display_name: base_name,
            provider: provider.to_string(),
            max_tokens,
            max_output_tokens,
            supports_thinking: None,
            thinking_budget: None,
            supports_thought_circulation: thought_circulation,
            supports_images,
            supports_video,
            supports_pdf,
        }];
    }

    efforts
        .iter()
        .map(|eff| AgyModelEntry {
            model_id: format!("{}-{}", raw.id, eff.suffix),
            display_name: format!("{base_name} ({})", eff.label),
            provider: provider.to_string(),
            max_tokens,
            max_output_tokens,
            supports_thinking: Some(true),
            thinking_budget: Some(eff.thinking_budget),
            supports_thought_circulation: thought_circulation,
            supports_images,
            supports_video,
            supports_pdf,
        })
        .collect()
}

fn input_price(raw: &GatewayModel) -> Option<f64> {
    raw.pricing
        .as_ref()?
        .input
        .as_deref()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

pub fn build_catalog_with_diagnostics(
    items: &[GatewayModel],
    seats: &[SeatSpec],
) -> CatalogBuildResult {
    build_catalog_inner(items, seats, true)
}

fn build_catalog_inner(
    items: &[GatewayModel],
    seats: &[SeatSpec],
    allow_fallback: bool,
) -> CatalogBuildResult {
    let language: Vec<&GatewayModel> = items
        .iter()
        .filter(|m| m.model_type.as_deref().is_none_or(|t| t == "language"))
        .collect();

    let mut seen_ids = HashSet::new();
    let mut selected: Vec<(&GatewayModel, Vec<AgyModelEntry>)> = Vec::new();
    let mut unmatched_seats = Vec::new();
    let mut dropped_seats = Vec::new();
    let mut total_slots = 0usize;

    for seat in seats {
        let Some(model) = resolve_seat(seat, &language) else {
            unmatched_seats.push(seat.pattern.clone());
            continue;
        };
        if !seen_ids.insert(model.id.as_str()) {
            continue;
        }
        let efforts = derive_efforts(model, seat.efforts.as_deref());
        let entries = build_entries_for_model(model, &efforts);
        // Never split a model's effort family across Antigravity's 32-slot boundary.
        if total_slots + entries.len() <= MAX_CUSTOM_MODELS {
            total_slots += entries.len();
            selected.push((model, entries));
        } else {
            dropped_seats.push(model.id.clone());
        }
    }

    if selected.is_empty() && allow_fallback {
        let fallback = fallback_models();
        let mut built = build_catalog_inner(&fallback, &default_seats(), false);
        built.unmatched_seats = unmatched_seats;
        built.dropped_seats = dropped_seats;
        return built;
    }

    let cheapest_google_low = selected
        .iter()
        .filter(|(m, _)| model_provider(m) == "google")
        .filter_map(|(m, entries)| {
            let low = entries
                .iter()
                .find(|e| e.model_id.ends_with("-low"))
                .map(|e| e.model_id.clone())?;
            Some((input_price(m).unwrap_or(f64::INFINITY), low))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, id)| id);

    let list: Vec<AgyModelEntry> = selected
        .into_iter()
        .flat_map(|(_, entries)| entries)
        .collect();

    let default_model_id = list
        .iter()
        .find(|e| e.provider == "google" && e.model_id.ends_with("-high"))
        .or_else(|| list.iter().find(|e| e.model_id.ends_with("-high")))
        .or_else(|| list.first())
        .map(|e| e.model_id.clone())
        .unwrap_or_default();

    let fast_model_id = cheapest_google_low
        .or_else(|| {
            list.iter()
                .find(|e| e.model_id.ends_with("-low"))
                .map(|e| e.model_id.clone())
        })
        .unwrap_or_else(|| default_model_id.clone());

    CatalogBuildResult {
        catalog: AgyCatalog {
            default_model_id: default_model_id.clone(),
            tiers: AgyTiers {
                flash_lite: vec![fast_model_id.clone()],
                flash: vec![fast_model_id],
                pro: vec![default_model_id],
            },
            list,
        },
        unmatched_seats,
        dropped_seats,
    }
}

fn fallback_model(
    id: &str,
    name: &str,
    efforts: &[&str],
    tags: &[&str],
    price_in: &str,
    context_window: u64,
    max_tokens: u64,
) -> GatewayModel {
    GatewayModel {
        id: id.into(),
        name: Some(name.into()),
        owned_by: None,
        model_type: Some("language".into()),
        released: Some(1),
        fast_variant_of: None,
        tags: tags.iter().map(|s| (*s).into()).collect(),
        reasoning_options: vec![ReasoningOption {
            option_type: "effort".into(),
            values: efforts.iter().map(|s| (*s).into()).collect(),
        }],
        pricing: Some(GatewayPricing {
            input: Some(price_in.into()),
        }),
        context_window: Some(context_window),
        max_tokens: Some(max_tokens),
    }
}

pub(crate) fn fallback_models() -> Vec<GatewayModel> {
    const GEMINI_TAGS: &[&str] = &["reasoning", "vision", "video-input", "file-input"];
    const OTHER_TAGS: &[&str] = &["reasoning", "vision", "file-input"];
    const LMHX: &[&str] = &["low", "medium", "high", "xhigh"];
    const LMH: &[&str] = &["low", "medium", "high"];
    const LMHM: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    vec![
        fallback_model(
            "google/gemini-4-neon",
            "Gemini 4 Neon",
            LMHX,
            GEMINI_TAGS,
            "0.000003",
            1_000_000,
            65_536,
        ),
        fallback_model(
            "google/gemini-4-carbon",
            "Gemini 4 Carbon",
            LMH,
            GEMINI_TAGS,
            "0.000004",
            1_000_000,
            65_536,
        ),
        fallback_model(
            "google/gemini-helium",
            "Gemini Helium",
            LMHX,
            GEMINI_TAGS,
            "0.0000015",
            1_048_576,
            65_536,
        ),
        fallback_model(
            "anthropic/claude-opus-5.5",
            "Claude Opus 5.5",
            LMHM,
            OTHER_TAGS,
            "0.000005",
            1_000_000,
            128_000,
        ),
        fallback_model(
            "anthropic/claude-sonnet-5.5",
            "Claude Sonnet 5.5",
            LMHM,
            OTHER_TAGS,
            "0.000003",
            1_000_000,
            128_000,
        ),
        fallback_model(
            "anthropic/claude-fable-5.2",
            "Claude Fable 5.2",
            LMHM,
            OTHER_TAGS,
            "0.000003",
            1_000_000,
            128_000,
        ),
        fallback_model(
            "anthropic/claude-haiku-5.5",
            "Claude Haiku 5.5",
            LMHM,
            OTHER_TAGS,
            "0.000001",
            1_000_000,
            128_000,
        ),
        fallback_model(
            "openai/gpt-6.3-astra",
            "GPT-6.3 Astra",
            LMHM,
            OTHER_TAGS,
            "0.000008",
            1_050_000,
            128_000,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use seats::parse_seats;

    #[test]
    fn splits_only_effort_suffixes_on_namespaced_models() {
        assert_eq!(
            split_effort_suffix("google/gemini-helium-high"),
            ("google/gemini-helium", Some("high"))
        );
        assert_eq!(
            split_effort_suffix("google/gemini-4-neon-xhigh"),
            ("google/gemini-4-neon", Some("xhigh"))
        );
        assert_eq!(
            split_effort_suffix("google/gemini-4-neon-fast-medium"),
            ("google/gemini-4-neon-fast", Some("medium"))
        );
        assert_eq!(
            split_effort_suffix("anthropic/claude-opus-5.5-max"),
            ("anthropic/claude-opus-5.5", Some("max"))
        );
        assert_eq!(
            split_effort_suffix("openai/gpt-6.3-astra-max"),
            ("openai/gpt-6.3-astra", Some("max"))
        );
        assert_eq!(
            split_effort_suffix("google/gemini-4-neon-fast"),
            ("google/gemini-4-neon-fast", None)
        );
        assert_eq!(
            split_effort_suffix("gemini-4-neon-high"),
            ("gemini-4-neon-high", None)
        );
    }

    #[test]
    fn fallback_catalog_fits_within_32_slot_limit_with_full_effort_groups() {
        let built = build_catalog_with_diagnostics(&fallback_models(), &default_seats());
        let cat = built.catalog;
        assert!(built.unmatched_seats.is_empty());
        assert!(built.dropped_seats.is_empty());
        assert_eq!(cat.list.len(), 31);
        assert!(cat.list.len() <= MAX_CUSTOM_MODELS);
        assert_eq!(cat.default_model_id, "google/gemini-4-neon-high");
        assert_eq!(cat.tiers.flash, vec!["google/gemini-helium-low"]);
        assert_eq!(cat.tiers.flash_lite, vec!["google/gemini-helium-low"]);
        assert_eq!(cat.tiers.pro, vec!["google/gemini-4-neon-high"]);
        assert!(cat.list.iter().any(|m| m.model_id == "google/gemini-helium-xhigh"
            && m.supports_thought_circulation.is_none()));
        assert!(cat.list.iter().any(|m| m.model_id == "anthropic/claude-opus-5.5-max"
            && m.supports_thought_circulation == Some(true)));
        assert!(cat.list.iter().any(|m| m.model_id == "openai/gpt-6.3-astra-max"
            && m.provider == "anthropic"
            && m.supports_images == Some(true)
            && m.supports_pdf == Some(true)
            && m.supports_thought_circulation == Some(true)));
    }

    #[test]
    fn wildcard_seats_pick_newest_non_fast_by_released_and_preserve_slot_order() {
        let mut opus_old = fallback_model(
            "anthropic/claude-opus-5",
            "Claude Opus 5",
            &["none", "low", "medium", "high", "xhigh", "max"],
            &["reasoning", "vision"],
            "0.000005",
            1_000_000,
            128_000,
        );
        opus_old.released = Some(100);
        let mut opus_new = fallback_model(
            "anthropic/claude-opus-6",
            "Claude Opus 6",
            &["low", "medium", "high", "xhigh", "max"],
            &["reasoning", "vision"],
            "0.000005",
            1_000_000,
            128_000,
        );
        opus_new.released = Some(200);
        let mut opus_fast = fallback_model(
            "anthropic/claude-opus-6-fast",
            "Claude Opus 6 (Fast)",
            &["low", "medium", "high", "xhigh", "max"],
            &["reasoning", "vision"],
            "0.00001",
            1_000_000,
            128_000,
        );
        opus_fast.released = Some(300);
        opus_fast.fast_variant_of = Some("anthropic/claude-opus-6".into());

        let helium = fallback_model(
            "google/gemini-helium",
            "Gemini Helium",
            &["minimal", "low", "medium", "high", "xhigh"],
            &["reasoning", "vision", "video-input", "file-input"],
            "0.0000015",
            1_048_576,
            1_048_576,
        );

        let seats = parse_seats(
            "# comment\n\
             google/gemini-helium\n\
             anthropic/claude-opus-*\n\
             anthropic/claude-opus-*-fast low,high\n",
        );
        let built =
            build_catalog_with_diagnostics(&[opus_old, opus_new, opus_fast, helium], &seats);
        let ids: Vec<&str> = built
            .catalog
            .list
            .iter()
            .map(|e| e.model_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "google/gemini-helium-low",
                "google/gemini-helium-medium",
                "google/gemini-helium-high",
                "google/gemini-helium-xhigh",
                "anthropic/claude-opus-6-low",
                "anthropic/claude-opus-6-medium",
                "anthropic/claude-opus-6-high",
                "anthropic/claude-opus-6-max",
                "anthropic/claude-opus-6-fast-low",
                "anthropic/claude-opus-6-fast-high",
            ]
        );
    }

    #[test]
    fn reports_unmatched_and_overflowed_seats_and_bounds_fallback_recursion() {
        let mut models = fallback_models();
        models.push(fallback_model(
            "openai/gpt-overflow",
            "GPT Overflow",
            &["low", "medium", "high", "max"],
            &["reasoning", "vision"],
            "0.00001",
            1_000_000,
            128_000,
        ));
        let mut seats = default_seats();
        seats.push(SeatSpec {
            pattern: "openai/typo-missing".into(),
            efforts: None,
        });
        seats.push(SeatSpec {
            pattern: "openai/gpt-overflow".into(),
            efforts: None,
        });

        let built = build_catalog_with_diagnostics(&models, &seats);
        assert_eq!(built.catalog.list.len(), 31);
        assert_eq!(built.unmatched_seats, vec!["openai/typo-missing"]);
        assert_eq!(built.dropped_seats, vec!["openai/gpt-overflow"]);

        // Empty upstream still falls back safely once and preserves unmatched seat diagnostics.
        let empty = build_catalog_with_diagnostics(&[], &parse_seats("openai/missing\n"));
        assert_eq!(empty.catalog.list.len(), 31);
        assert_eq!(empty.unmatched_seats, vec!["openai/missing"]);

        // Direct non-fallback call on empty input terminates without recursing.
        let non_recursive = build_catalog_inner(&[], &parse_seats("openai/missing\n"), false);
        assert!(non_recursive.catalog.list.is_empty());
    }
}
