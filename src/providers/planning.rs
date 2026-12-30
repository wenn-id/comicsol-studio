//! Provider-neutral planning: strict JSON schemas, deterministic assembly, repair loop, and QA prompts.

use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::engine;

pub const ANCHORS: &[&str] = &[
    "top-left",
    "top-center",
    "top-right",
    "middle-left",
    "middle-right",
    "bottom-left",
    "bottom-center",
    "bottom-right",
];
pub const MAX_PANELS: usize = 12;
pub const REPAIR_ROUNDS: usize = 2;

/// A provider call failed; message is safe to show the creator.
#[derive(Debug, Clone, Error)]
#[error("{0}")]
pub struct ProviderError(pub String);

#[derive(Debug, Clone)]
pub struct PlanRequest {
    pub title: String,
    pub source: String,
    pub language: String,
    pub page_count: usize,
}

fn s_string() -> Value {
    json!({ "type": "string" })
}

fn s_strings() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}

fn s_nullable(schema: Value) -> Value {
    json!({ "anyOf": [schema, { "type": "null" }] })
}

fn s_object(properties: Vec<(&str, Value)>) -> Value {
    let required: Vec<&str> = properties.iter().map(|(k, _)| *k).collect();
    let mut props = Map::new();
    for (k, v) in properties {
        props.insert(k.to_string(), v);
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": props,
    })
}

/// Strict JSON schema for a plan draft (every key required, optional values nullable).
pub fn draft_schema() -> Value {
    let layouts: Vec<String> = engine::layouts().keys().cloned().collect();
    let text_item = s_object(vec![
        (
            "kind",
            json!({ "type": "string", "enum": ["dialogue", "caption", "sfx"] }),
        ),
        ("speaker", s_nullable(s_string())),
        (
            "voice_source",
            s_nullable(json!({ "type": "string", "enum": ["human", "device"] })),
        ),
        (
            "speaker_anchor",
            s_nullable(json!({ "type": "array", "items": { "type": "number" } })),
        ),
        ("content", s_string()),
        ("anchor", json!({ "type": "string", "enum": ANCHORS })),
        (
            "render_mode",
            s_nullable(
                json!({ "type": "string", "enum": ["generated-visual", "deterministic-lettering"] }),
            ),
        ),
    ]);
    let panel = s_object(vec![
        ("scene_id", s_string()),
        ("beat", s_string()),
        ("characters", s_strings()),
        ("shot", s_string()),
        ("composition", s_string()),
        ("action", s_string()),
        ("expression", s_string()),
        ("lighting", s_string()),
        ("continuity", s_strings()),
        ("negative", s_strings()),
        ("text", json!({ "type": "array", "items": text_item })),
    ]);

    s_object(vec![
        (
            "storyPlan",
            s_object(vec![
                ("title", s_string()),
                ("logline", s_string()),
                ("theme", s_string()),
                ("tone", s_strings()),
                ("setting", s_string()),
                ("beginning", s_string()),
                ("turn", s_string()),
                ("climax", s_string()),
                ("ending", s_string()),
                (
                    "scenes",
                    json!({
                        "type": "array",
                        "items": s_object(vec![
                            ("id", s_string()),
                            ("purpose", s_string()),
                            ("location", s_string()),
                            ("time", s_string()),
                            ("characters", s_strings()),
                            ("continuity_anchor", s_string()),
                        ])
                    }),
                ),
            ]),
        ),
        (
            "characters",
            json!({
                "type": "array",
                "items": s_object(vec![
                    ("id", s_string()),
                    ("name", s_string()),
                    ("role", s_string()),
                    ("age_band", s_string()),
                    ("pronouns", s_string()),
                    ("personality", s_strings()),
                    ("motivation", s_string()),
                    ("speech", s_string()),
                    (
                        "visual_fingerprint",
                        s_object(vec![
                            ("silhouette", s_string()),
                            ("face", s_string()),
                            ("hair", s_string()),
                            ("wardrobe", s_string()),
                            ("palette", s_strings()),
                            ("signature_props", s_strings()),
                            ("invariants", s_strings()),
                            ("avoid", s_strings()),
                        ]),
                    ),
                ])
            }),
        ),
        (
            "pages",
            json!({
                "type": "array",
                "items": s_object(vec![
                    ("layout", json!({ "type": "string", "enum": layouts })),
                    ("panels", json!({ "type": "array", "items": panel })),
                ])
            }),
        ),
    ])
}

pub const SYSTEM_PROMPT: &str = "\
You are the story and storyboard writer for Comic Sol, a deterministic comic production \
engine. You turn a creator's idea into a short comic plan that an image model will draw \
panel by panel and that the engine will letter and compose.

Write original work. Keep the rating teen: no explicit sexual content, no graphic gore, \
no real people, no apparent minors in mature situations. Do not imitate a living \
artist's style or reuse trademarked characters.

How the plan is used:
- Every visual description is pasted verbatim into image prompts, so describe concrete \
visible facts (shape, color, material, light direction), never feelings about the image.
- Dialogue, captions, and lettered sound effects are drawn later by the engine in \
balloons, so panels must leave space for them and the image model must not draw text.
- The engine checks continuity mechanically, so repeated facts must be repeated exactly.

Rules the engine enforces:
1. IDs (scene ids, character ids) are lowercase: a letter, then letters, digits, or \
hyphens, at most 48 characters, e.g. \"rooftop-chase\", \"mara\".
2. Story: 2 to 5 scenes. Each scene lists the ids of characters in it; every one must \
exist in characters. continuity_anchor fixes visible architecture, palette, time, and \
light sources reused across that scene's panels.
3. Characters: every speaking or recurring character. visual_fingerprint.invariants has \
2 to 5 short, panel-checkable facts (e.g. \"red scarf\", \"scar over left eye\"). palette, \
signature_props, and avoid are lists of short strings (avoid always includes \
\"generated text\").
4. Pages: exactly the requested number of pages. Each page picks a layout, and its panel \
count must match the layout: full-page 1, two-horizontal 2, three-horizontal 3, \
hero-top-two-bottom 3, two-top-hero-bottom 3. At most 12 panels in the whole comic. \
Panels are listed in reading order.
5. Each panel: scene_id names a story scene; characters lists the ids visible in the \
panel (a subset of that scene's characters); shot names shot size and camera angle; \
composition places subjects and keeps text-safe space; action and expression are visible; \
lighting gives key and fill direction.
6. continuity entries are written \"owner-id:fact\", where owner-id is a character or the \
panel's scene and fact is copied EXACTLY from that character's invariants or that scene's \
continuity_anchor. Include each visible character's most visible invariant.
7. negative lists what must not appear: always \"generated text\", \"speech bubbles\", \
\"watermark\", plus panel-specific failures to avoid.
8. text: 0 to 3 items per panel, at most 45 words per panel in total. Dialogue at most \
32 words but size it to the panel: about 14 words fit a narrow panel, short lines read \
best. Captions at most 45 words, sound effects at most 3 words.
   - dialogue: speaker is a character id that is in the panel's characters; voice_source \
is \"human\" (or \"device\" for phones, radios, speakers); speaker_anchor is [x, y] in 0..1 \
panel coordinates on the speaker's mouth or the device. Two different speakers' anchors \
must be at least 0.1 apart; one speaker keeps one anchor per panel. render_mode null.
   - caption: speaker, voice_source, speaker_anchor, render_mode all null.
   - sfx: speaker, voice_source, speaker_anchor null; render_mode \"generated-visual\" when \
the artwork should paint it, \"deterministic-lettering\" when it must be exact.
   - anchor places the balloon: top-left, top-center, top-right, middle-left, \
middle-right, bottom-left, bottom-center, bottom-right. Put balloons where they do not \
cover the speaker's face.
9. Write all story text and lettering in the requested language. IDs stay in English.

Return only the JSON object the schema describes.";

pub fn user_prompt(request: &PlanRequest, issues: Option<&[String]>) -> String {
    let mut lines = vec![
        format!("Title: {}", request.title),
        format!("Language: {}", request.language),
        format!("Pages: {}", request.page_count),
        String::new(),
        "Creator's idea:".to_string(),
        request.source.trim().to_string(),
    ];
    if let Some(issues) = issues
        && !issues.is_empty()
    {
        lines.push(String::new());
        lines.push(
            "Your previous plan failed the engine's validation. Fix every issue below and \
             return the complete corrected plan:"
                .to_string(),
        );
        for issue in issues.iter().take(40) {
            lines.push(format!("- {issue}"));
        }
    }
    lines.join("\n")
}

/// Turn a model draft into the three canonical engine documents.
pub fn assemble(draft: &Value) -> Value {
    let layout_rects = engine::layouts();
    let mut story = draft
        .get("storyPlan")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    story.insert("schema_version".to_string(), json!("1.0"));
    story.insert("rating".to_string(), json!("teen"));

    let mut characters = Vec::new();
    if let Some(arr) = draft.get("characters").and_then(Value::as_array) {
        for character in arr {
            let mut entry = character.as_object().cloned().unwrap_or_default();
            let cid = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            entry.insert(
                "reference_path".to_string(),
                json!(format!("references/characters/{cid}.png")),
            );
            characters.push(Value::Object(entry));
        }
    }

    let mut pages = Vec::new();
    if let Some(page_arr) = draft.get("pages").and_then(Value::as_array) {
        for (page_idx0, page) in page_arr.iter().enumerate() {
            let page_index = page_idx0 + 1;
            let layout = page.get("layout").and_then(Value::as_str).unwrap_or("");
            let rects = layout_rects.get(layout);
            let mut panels = Vec::new();
            if let Some(panel_arr) = page.get("panels").and_then(Value::as_array) {
                for (order_idx0, panel) in panel_arr.iter().enumerate() {
                    let order = order_idx0 + 1;
                    let panel_id = format!("p{page_index:02}-{order:02}");
                    let mut entry = Map::new();
                    if let Some(obj) = panel.as_object() {
                        for (k, v) in obj {
                            if k != "text" {
                                entry.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    entry.insert("id".to_string(), json!(panel_id));
                    entry.insert("order".to_string(), json!(order));
                    if let Some(rect) = rects.and_then(|r| r.get(order - 1)) {
                        entry.insert("rect".to_string(), rect.clone());
                    }

                    let mut texts = Vec::new();
                    if let Some(text_arr) = panel.get("text").and_then(Value::as_array) {
                        for (num_idx0, item) in text_arr.iter().enumerate() {
                            let number = num_idx0 + 1;
                            let mut text = Map::new();
                            if let Some(obj) = item.as_object() {
                                for (k, v) in obj {
                                    if !v.is_null() || k == "speaker" {
                                        text.insert(k.clone(), v.clone());
                                    }
                                }
                            }
                            text.insert(
                                "id".to_string(),
                                json!(format!("{panel_id}-t{number:02}")),
                            );
                            text.insert("priority".to_string(), json!(number));
                            let kind = text
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if kind != "dialogue" {
                                text.insert("speaker".to_string(), Value::Null);
                                text.remove("voice_source");
                                text.remove("speaker_anchor");
                            }
                            if kind != "sfx" {
                                text.remove("render_mode");
                            }
                            texts.push(Value::Object(text));
                        }
                    }
                    entry.insert("text".to_string(), Value::Array(texts));
                    panels.push(Value::Object(entry));
                }
            }
            pages.push(json!({
                "number": page_index,
                "layout": page.get("layout").cloned().unwrap_or(Value::Null),
                "panels": panels,
            }));
        }
    }

    json!({
        "storyPlan": Value::Object(story),
        "characterBible": {
            "schema_version": "1.0",
            "characters": characters,
        },
        "storyboard": {
            "schema_version": "1.0",
            "pages": pages,
        },
    })
}

/// Ask the model for a plan, repairing against engine validation up to 2 rounds.
pub fn draft_plan<F, P>(
    request: &PlanRequest,
    mut complete_json: F,
    mut on_round: P,
) -> Result<(Value, Vec<String>), ProviderError>
where
    F: FnMut(&str, &str, &Value) -> Result<Value, ProviderError>,
    P: FnMut(usize, &[String]),
{
    let schema = draft_schema();
    let mut issues: Vec<String> = Vec::new();
    let mut documents = json!({});

    for round_number in 0..=REPAIR_ROUNDS {
        let prompt = user_prompt(
            request,
            if issues.is_empty() {
                None
            } else {
                Some(&issues)
            },
        );
        let draft = complete_json(SYSTEM_PROMPT, &prompt, &schema)?;
        documents = assemble(&draft);
        issues = engine::validate_plan(&documents, 4).map_err(|e| ProviderError(e.to_string()))?;
        let pages = documents
            .get("storyboard")
            .and_then(|s| s.get("pages"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if pages.len() != request.page_count {
            issues.push(format!(
                "storyboard.pages: write exactly {} pages",
                request.page_count
            ));
        }
        let panel_total: usize = pages
            .iter()
            .filter_map(|p| p.get("panels").and_then(Value::as_array))
            .map(Vec::len)
            .sum();
        if panel_total > MAX_PANELS {
            issues.push(format!("storyboard: at most {MAX_PANELS} panels in total"));
        }
        on_round(round_number, &issues);
        if issues.is_empty() {
            break;
        }
    }

    Ok((documents, issues))
}

pub fn parse_json_text(text: &str) -> Result<Value, ProviderError> {
    let parsed: Value = serde_json::from_str(text)
        .map_err(|_| ProviderError("The model returned text that is not JSON.".to_string()))?;
    if !parsed.is_object() {
        return Err(ProviderError(
            "The model returned JSON that is not an object.".to_string(),
        ));
    }
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// Visual review
// ---------------------------------------------------------------------------

pub const REVIEW_SYSTEM_PROMPT: &str = "\
You are the visual QA reviewer for Comic Sol. You look at one generated comic panel or \
one composed page and judge it against the plan it was drawn from.

For every check, give a result (pass, warning, fail), a severity (error for a defect \
that must be redrawn, warning for something the creator can accept), and evidence: one \
specific sentence naming what you actually see in this image (where, what, which \
character). Never write generic verdicts such as \"looks good\" or \"ok\", and never repeat \
the same sentence for two checks. If the image does not let you judge a check, say \
exactly what is missing and use warning.

Return only the JSON object the schema describes.";

fn panel_check_guide(check: &str) -> &'static str {
    match check {
        "character-identity" => "each character matches the identity expectations listed",
        "anatomy" => "hands, limbs, faces, and proportions are anatomically coherent",
        "action" => "the panel shows the scripted action and beat",
        "composition" => {
            "shot, framing, and subject placement follow the storyboard, with space left for lettering"
        }
        "continuity" => {
            "the listed continuity facts and the scene anchor are visible and consistent"
        }
        "text-free" => {
            "no generated letters, words, speech bubbles, captions, logos, or watermarks (except authored generated-visual sound effects)"
        }
        "technical" => {
            "the image is clean: no artifacts, seams, blur, duplicated objects, or cropping errors"
        }
        _ => "matches the storyboard plan",
    }
}

fn page_check_guide(check: &str) -> &'static str {
    match check {
        "face-action-obstruction" => "no balloon or caption covers a face or the key action",
        "bubble-tail-direction" => {
            "every dialogue balloon's tail points at the character who speaks"
        }
        "accidental-text-watermark" => {
            "the page has no stray generated text, signatures, or watermarks"
        }
        _ => "matches the composed page expectations",
    }
}

pub fn review_schema(check_ids: &[String], kind: &str) -> Result<Value, ProviderError> {
    let check = s_object(vec![
        ("id", json!({ "type": "string", "enum": check_ids })),
        (
            "result",
            json!({ "type": "string", "enum": ["pass", "warning", "fail"] }),
        ),
        (
            "severity",
            json!({ "type": "string", "enum": ["warning", "error"] }),
        ),
        ("evidence", s_string()),
    ]);
    let mut properties = vec![("checks", json!({ "type": "array", "items": check }))];
    if kind == "panel" {
        let catalog = engine::check_catalog().map_err(|e| ProviderError(e.to_string()))?;
        let traits = catalog.get("traits").cloned().unwrap_or_else(|| json!([]));
        properties.push((
            "assessments",
            json!({
                "type": "array",
                "items": s_object(vec![
                    ("character_id", s_string()),
                    ("trait", json!({ "type": "string", "enum": traits })),
                    ("result", json!({ "type": "string", "enum": ["pass", "warning", "fail"] })),
                    ("severity", json!({ "type": "string", "enum": ["warning", "error"] })),
                    ("evidence", s_string()),
                ])
            }),
        ));
    } else {
        properties.push((
            "balloons",
            json!({
                "type": "array",
                "items": s_object(vec![
                    ("key", s_string()),
                    ("result", json!({ "type": "string", "enum": ["pass", "fail"] })),
                ])
            }),
        ));
    }
    Ok(s_object(properties))
}

pub fn panel_review_prompt(context: &Value) -> String {
    let panel = context.get("panel").cloned().unwrap_or_else(|| json!({}));
    let panel_id = panel.get("id").and_then(Value::as_str).unwrap_or("");
    let guide = context
        .get("checks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|c| format!("- {c}: {}", panel_check_guide(c)))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let mut lines = vec![
        format!("Review panel {panel_id}. Return the checks in this order:"),
        guide,
        String::new(),
        "Storyboard entry for this panel:".to_string(),
        serde_json::to_string(&panel).unwrap_or_else(|_| "{}".to_string()),
    ];
    let chars = context
        .get("characters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !chars.is_empty() {
        lines.push(String::new());
        lines.push(
            "Also return one assessment for every character and trait below, in this order. \
             Compare what you see with the expected value:"
                .to_string(),
        );
        for character in chars {
            let cid = character
                .get("characterId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(traits) = character.get("traits").and_then(Value::as_array) {
                for t in traits {
                    let tname = t.get("trait").and_then(Value::as_str).unwrap_or("");
                    let expected = serde_json::to_string(t.get("expected").unwrap_or(&Value::Null))
                        .unwrap_or_else(|_| "null".to_string());
                    lines.push(format!("- {cid} / {tname}: expected {expected}"));
                }
            }
        }
    } else {
        lines.push(String::new());
        lines.push("This panel has no characters: return an empty assessments list.".to_string());
    }
    lines.join("\n")
}

pub fn page_review_prompt(context: &Value) -> String {
    let number = context.get("number").and_then(Value::as_u64).unwrap_or(0);
    let guide = context
        .get("checks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|c| format!("- {c}: {}", page_check_guide(c)))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let mut lines = vec![
        format!("Review composed page {number}. Return the checks in this order:"),
        guide,
        String::new(),
        "Then judge each dialogue balloon's tail: pass when it points at its speaker.".to_string(),
    ];
    let balloons = context
        .get("balloons")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if balloons.is_empty() {
        lines.push("- This page has no dialogue: return an empty balloons list.".to_string());
    } else {
        for balloon in balloons {
            let pid = balloon.get("panelId").and_then(Value::as_str).unwrap_or("");
            let tid = balloon.get("textId").and_then(Value::as_str).unwrap_or("");
            let speaker = balloon.get("speaker").and_then(Value::as_str).unwrap_or("");
            let content = serde_json::to_string(balloon.get("content").unwrap_or(&Value::Null))
                .unwrap_or_else(|_| "null".to_string());
            lines.push(format!(
                "- key {pid}/{tid}: {speaker} says {content} (panel {pid})"
            ));
        }
    }
    lines.join("\n")
}
