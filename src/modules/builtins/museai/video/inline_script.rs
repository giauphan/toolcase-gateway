//! Inline screenplay parser for multi-scene video prompts (`Cảnh 1..6` / `Scene 1..6`).
//!
//! Studio UI and chat/bot clients submit a single `prompt` string (with `duration: 60`) rather
//! than a structured JSON `scenes` array. Without inline decomposition, auto-expansion duplicates
//! all 6 voiceovers into every 10-second clip turn, causing Muse AI to repeat earlier voiceovers
//! and drop closing scenes. This parser isolates each numbered scene into its own `SceneSpec`
//! while preserving shared visual style and narrator voice persona anchors.

use super::attachment::VideoAttachment;
use super::scenes::{
    MultiScenePlan, SceneSpec, MAX_MULTI_SCENE_COUNT, MAX_MULTI_SCENE_TOTAL_SECS,
    MAX_SINGLE_CLIP_SECS,
};
use crate::providers::museai::media::validate_prompt_text;

const SCENE_HEADING_PREFIXES: &[&str] = &[
    "phân cảnh",
    "phan canh",
    "cảnh",
    "canh",
    "scene",
    "shot",
    "clip",
];

const EDITORIAL_META_PREFIXES: &[&str] = &[
    "tiêu đề:",
    "tieu de:",
    "title:",
    "tỷ lệ khung hình:",
    "ty le khung hinh:",
    "tỉ lệ khung hình:",
    "aspect ratio:",
    "cấu trúc:",
    "cau truc:",
    "structure:",
    "thời lượng:",
    "thoi luong:",
    "duration:",
];

const STYLE_LABEL_PREFIXES: &[&str] = &[
    "phong cách:",
    "phong cach:",
    "style:",
    "visual style:",
    "nhân vật:",
    "nhan vat:",
    "character:",
];

const VOICEOVER_LABELS: &[&str] = &[
    "voiceover",
    "voice over",
    "lời thoại",
    "loi thoai",
    "thoại",
    "narration",
    "vo",
];

const VISUAL_LABELS: &[&str] = &[
    "hình ảnh",
    "hinh anh",
    "visual",
    "image",
    "cảnh quay",
    "prompt",
];

const AUDIO_LABELS: &[&str] = &[
    "âm thanh",
    "am thanh",
    "audio",
    "sfx",
    "sound",
    "nhạc nền",
    "nhạc",
    "music",
];

#[derive(Debug)]
struct RawInlineScene {
    number: usize,
    heading_title: String,
    parsed_duration: Option<u64>,
    lines: Vec<String>,
}

#[derive(Default)]
struct ParsedSceneFields {
    visuals: Vec<String>,
    voiceovers: Vec<String>,
    audios: Vec<String>,
    freeform: Vec<String>,
    local_persona: Option<String>,
}

fn strip_markdown_decorations(line: &str) -> &str {
    let mut s = line.trim();
    while let Some(rest) = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix('*'))
        .or_else(|| s.strip_prefix('-'))
        .or_else(|| s.strip_prefix('['))
    {
        s = rest.trim_start();
    }
    while let Some(rest) = s.strip_suffix('*').or_else(|| s.strip_suffix(']')) {
        s = rest.trim_end();
    }
    s.trim()
}

fn parse_mmss_seconds(token: &str) -> Option<u64> {
    let (m_str, s_str) = token.trim().split_once(':')?;
    if m_str.len() > 2 || s_str.len() != 2 {
        return None;
    }
    let mins = m_str.parse::<u64>().ok()?;
    let secs = s_str.parse::<u64>().ok()?;
    (secs < 60).then_some(mins * 60 + secs)
}

fn parse_time_span_secs(inside: &str) -> Option<u64> {
    for sep in ["–", "—", "-", "to", "~"] {
        let Some((lhs, rhs)) = inside.split_once(sep) else {
            continue;
        };
        let (Some(start), Some(end)) = (parse_mmss_seconds(lhs), parse_mmss_seconds(rhs)) else {
            continue;
        };
        if end > start {
            return Some((end - start).clamp(1, MAX_SINGLE_CLIP_SECS));
        }
    }
    None
}

/// Extracts clip duration from parenthetical markers like `(0:00 – 0:10)` or `(10s)`.
fn parse_heading_duration_secs(rest: &str) -> Option<u64> {
    let open = rest.find('(')?;
    let close = rest[open + 1..].find(')')? + open + 1;
    let inside = rest[open + 1..close].trim();
    if let Some(span_secs) = parse_time_span_secs(inside) {
        return Some(span_secs);
    }

    let lower = inside.to_ascii_lowercase();
    let digits = lower
        .strip_suffix("giây")
        .or_else(|| lower.strip_suffix("sec"))
        .or_else(|| lower.strip_suffix("secs"))
        .or_else(|| lower.strip_suffix('s'))?
        .trim();
    let secs = digits.parse::<u64>().ok()?;
    (secs > 0).then(|| secs.min(MAX_SINGLE_CLIP_SECS))
}

fn strip_scene_keyword<'a>(cleaned: &'a str, lower: &str) -> Option<&'a str> {
    for kw in SCENE_HEADING_PREFIXES {
        let Some(rest) = lower.strip_prefix(kw) else {
            continue;
        };
        if rest.starts_with(char::is_whitespace) {
            return cleaned.get(kw.len()..).map(str::trim_start);
        }
    }
    None
}

fn is_valid_heading_tail(tail: &str) -> bool {
    tail.is_empty()
        || [':', '-', '–', '—', '(', '[', '*', '/']
            .iter()
            .any(|ch| tail.starts_with(*ch))
}

fn match_scene_heading(line: &str) -> Option<(usize, Option<u64>, String)> {
    let cleaned = strip_markdown_decorations(line);
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_lowercase();
    let rest = strip_scene_keyword(cleaned, &lower)?;
    let digit_len = rest.chars().take_while(char::is_ascii_digit).count();
    if digit_len == 0 || digit_len > 2 {
        return None;
    }
    let num = rest[..digit_len].parse::<usize>().ok()?;
    if num == 0 || num > MAX_MULTI_SCENE_COUNT {
        return None;
    }
    let tail = rest[digit_len..].trim_start();
    if !is_valid_heading_tail(tail) {
        return None;
    }
    let dur = parse_heading_duration_secs(tail);
    Some((num, dur, cleaned.to_string()))
}

fn extract_inline_heading_body(heading_title: &str) -> Option<String> {
    let search_slice = match (heading_title.find(':'), heading_title.find('(')) {
        (Some(c_idx), Some(p_idx)) if p_idx < c_idx => {
            let close_idx = heading_title[p_idx + 1..].find(')')? + p_idx + 1;
            &heading_title[close_idx + 1..]
        }
        _ => heading_title,
    };
    let after_sep = search_slice
        .split_once(':')
        .or_else(|| search_slice.split_once('—'))
        .or_else(|| search_slice.split_once('–'))
        .or_else(|| search_slice.split_once('-'))
        .map(|(_, r)| r.trim())?;
    let clean = strip_markdown_decorations(after_sep);
    (!clean.is_empty()).then(|| clean.to_string())
}

fn extract_style_preamble_line(raw: &str) -> Option<String> {
    let cleaned = strip_markdown_decorations(raw);
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_lowercase();
    if EDITORIAL_META_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return None;
    }
    let stripped = STYLE_LABEL_PREFIXES
        .iter()
        .find_map(|prefix| {
            lower
                .strip_prefix(prefix)
                .and_then(|_| cleaned.split_once(':').map(|(_, v)| v.trim()))
        })
        .unwrap_or(cleaned);
    (!stripped.is_empty()).then(|| stripped.to_string())
}

fn extract_style_preamble(preamble_lines: &[String]) -> Option<String> {
    let kept: Vec<String> = preamble_lines
        .iter()
        .filter_map(|line| extract_style_preamble_line(line))
        .collect();
    (!kept.is_empty()).then(|| kept.join(". "))
}

fn parse_after_label_keyword(after_kw: &str) -> Option<(Option<String>, &str)> {
    let trimmed = after_kw.trim_start();
    if let Some(rest) = trimmed.strip_prefix(':') {
        return Some((None, rest.trim()));
    }
    let after_open = trimmed.strip_prefix('(')?;
    let close_idx = after_open.find(')')?;
    let note = after_open[..close_idx].trim();
    let rest = after_open[close_idx + 1..].trim_start().strip_prefix(':')?;
    let note_lower = note.to_lowercase();
    let persona = (!note.is_empty()
        && !note_lower.contains("prompt gợi ý")
        && !note_lower.contains("suggested"))
    .then(|| note.to_string());
    Some((persona, rest.trim()))
}

fn split_label_and_parenthetical<'a>(
    line: &'a str,
    prefixes: &[&str],
) -> Option<(Option<String>, &'a str)> {
    let lower = line.to_lowercase();
    for p in prefixes {
        if lower.starts_with(p) {
            if let Some(parsed) = parse_after_label_keyword(&line[p.len()..]) {
                return Some(parsed);
            }
        }
    }
    None
}

fn push_non_empty(target: &mut Vec<String>, text: &str) {
    if !text.is_empty() {
        target.push(text.to_string());
    }
}

fn classify_scene_line(
    cleaned: &str,
    fields: &mut ParsedSceneFields,
    inherited_voice_persona: &mut Option<String>,
) {
    if let Some((persona, vo_text)) = split_label_and_parenthetical(cleaned, VOICEOVER_LABELS) {
        if let Some(p) = persona {
            if inherited_voice_persona.is_none() {
                *inherited_voice_persona = Some(p.clone());
            }
            fields.local_persona = Some(p);
        }
        push_non_empty(&mut fields.voiceovers, vo_text);
        return;
    }
    if let Some((_, vis_text)) = split_label_and_parenthetical(cleaned, VISUAL_LABELS) {
        push_non_empty(&mut fields.visuals, vis_text);
        return;
    }
    if let Some((_, aud_text)) = split_label_and_parenthetical(cleaned, AUDIO_LABELS) {
        push_non_empty(&mut fields.audios, aud_text);
        return;
    }
    fields.freeform.push(cleaned.to_string());
}

fn format_voiceover_clause(
    voiceovers: &[String],
    persona_ref: Option<&str>,
    has_audio_cue: bool,
) -> Option<String> {
    if voiceovers.is_empty() {
        return has_audio_cue.then(|| "No spoken dialogue or voiceover in this shot.".to_string());
    }
    let vo_joined = voiceovers.join(" ");
    let prefix = match persona_ref {
        Some(p) => format!("Voiceover ({p})"),
        None => "Voiceover".to_string(),
    };
    Some(format!(
        "{prefix} — speak ONLY this exact line once during this shot and do NOT repeat or add any other dialogue: {vo_joined}"
    ))
}

fn compose_isolated_scene_prompt(
    scene_num: usize,
    total_scenes: usize,
    raw: &RawInlineScene,
    global_style: Option<&str>,
    inherited_voice_persona: &mut Option<String>,
) -> String {
    let mut fields = ParsedSceneFields::default();
    for line in &raw.lines {
        let cleaned = strip_markdown_decorations(line);
        if !cleaned.is_empty() {
            classify_scene_line(cleaned, &mut fields, inherited_voice_persona);
        }
    }
    if fields.visuals.is_empty()
        && fields.voiceovers.is_empty()
        && fields.audios.is_empty()
        && fields.freeform.is_empty()
    {
        if let Some(inline_body) = extract_inline_heading_body(&raw.heading_title) {
            fields.freeform.push(inline_body);
        }
    }

    let mut parts: Vec<String> = Vec::with_capacity(6);
    parts.push(format!("Shot {scene_num} of {total_scenes}."));
    if let Some(style) = global_style.filter(|s| !s.is_empty()) {
        parts.push(format!("Visual style & character consistency: {style}."));
    }
    if !fields.visuals.is_empty() {
        parts.push(format!("Visual action: {}", fields.visuals.join(" ")));
    }
    if !fields.freeform.is_empty() {
        parts.push(fields.freeform.join(" "));
    }
    let persona_ref = fields
        .local_persona
        .as_deref()
        .or(inherited_voice_persona.as_deref());
    if let Some(vo_clause) =
        format_voiceover_clause(&fields.voiceovers, persona_ref, !fields.audios.is_empty())
    {
        parts.push(vo_clause);
    }
    if !fields.audios.is_empty() {
        parts.push(format!("Sound & music: {}", fields.audios.join(" ")));
    }
    parts.join(" ")
}

fn collect_raw_inline_scenes(prompt: &str) -> (Vec<String>, Vec<RawInlineScene>) {
    let mut preamble: Vec<String> = Vec::new();
    let mut raw_scenes: Vec<RawInlineScene> = Vec::new();
    for line in prompt.lines() {
        if let Some((num, dur, heading_title)) = match_scene_heading(line) {
            if num == raw_scenes.len() + 1 && raw_scenes.len() < MAX_MULTI_SCENE_COUNT {
                raw_scenes.push(RawInlineScene {
                    number: num,
                    heading_title,
                    parsed_duration: dur,
                    lines: Vec::new(),
                });
                continue;
            }
        }
        if let Some(curr) = raw_scenes.last_mut() {
            curr.lines.push(line.to_string());
        } else {
            preamble.push(line.to_string());
        }
    }
    (preamble, raw_scenes)
}

fn resolve_inline_durations(
    raw_scenes: &[RawInlineScene],
    explicit_requested_duration: Option<u64>,
) -> Vec<u64> {
    let scene_count = raw_scenes.len() as u64;
    let default_per_scene = explicit_requested_duration
        .map(|d| (d / scene_count).clamp(1, MAX_SINGLE_CLIP_SECS))
        .unwrap_or(MAX_SINGLE_CLIP_SECS);
    let mut durations: Vec<u64> = raw_scenes
        .iter()
        .map(|s| s.parsed_duration.unwrap_or(default_per_scene))
        .collect();
    if durations.iter().sum::<u64>() > MAX_MULTI_SCENE_TOTAL_SECS {
        durations.fill((MAX_MULTI_SCENE_TOTAL_SECS / scene_count).clamp(1, MAX_SINGLE_CLIP_SECS));
    }
    durations
}

/// Attempts to parse an inline multi-scene screenplay (`Cảnh 1..N` / `Scene 1..N`) from a single
/// `prompt` string into isolated `<= 10s` [`SceneSpec`] turns (`auto_expanded = false`).
pub fn try_parse_inline_script_scenes(
    prompt: &str,
    explicit_requested_duration: Option<u64>,
    continuity: bool,
    base_attachments: &[VideoAttachment],
) -> Option<MultiScenePlan> {
    let (preamble, raw_scenes) = collect_raw_inline_scenes(prompt);
    if raw_scenes.len() < 2 {
        return None;
    }

    let scene_count = raw_scenes.len();
    let durations = resolve_inline_durations(&raw_scenes, explicit_requested_duration);
    let global_style = extract_style_preamble(&preamble);
    let mut inherited_voice_persona: Option<String> = None;
    let mut specs = Vec::with_capacity(scene_count);
    let mut total_duration = 0u64;

    for (idx, (raw, clip_dur)) in raw_scenes.iter().zip(durations).enumerate() {
        let composed = compose_isolated_scene_prompt(
            raw.number,
            scene_count,
            raw,
            global_style.as_deref(),
            &mut inherited_voice_persona,
        );
        let validated_prompt = validate_prompt_text(&composed).ok()?;
        let attachments = if idx == 0 {
            base_attachments.to_vec()
        } else {
            Vec::new()
        };
        let attachment_urls = attachments
            .iter()
            .map(|a| a.as_reference().to_string())
            .collect();
        total_duration = total_duration.saturating_add(clip_dur);
        specs.push(SceneSpec {
            index: raw.number,
            title: Some(raw.heading_title.clone()),
            prompt: validated_prompt,
            duration: clip_dur,
            attachments,
            attachment_urls,
        });
    }

    Some(MultiScenePlan {
        scenes: specs,
        total_duration,
        continuity,
        auto_expanded: false,
    })
}

#[cfg(test)]
mod tests {
    use crate::providers::museai::video::scenes::parse_multi_scene_plan;

    const FOX_SCRIPT: &str = "\
Tiêu đề: Why You Always Feel Tired (The Fox and the Stones)
Tỷ lệ khung hình: 9:16 (Dọc)
Cấu trúc: 6 cảnh × 10 giây
Phong cách: 3D Pixar-style animation, warm golden hour lighting, cinematic 8K.

Cảnh 1 (0:00 – 0:10): Hook gây tò mò
Voiceover (Giọng nam trầm ấm, chậm rãi): \"Have you ever wondered why you feel exhausted?\"
Hình ảnh (Prompt gợi ý): A tired orange fox walking up a misty hill.
Âm thanh: Tiếng gió thổi nhẹ.

Cảnh 2 (0:10 – 0:20): Khai triển
Voiceover: \"Every time someone hurts you, you pick up a stone.\"
Hình ảnh: The fox picks up a sharp stone by a puddle.

Cảnh 3 (0:20 – 0:30): Đẩy cao cảm xúc
Voiceover: \"At first, one stone feels like nothing.\"
Hình ảnh: Wide shot along a cliff path in starting rain.

Cảnh 4 (0:30 – 0:40): Cao trào
Voiceover: \"Years pass. You forget why you even picked them up.\"
Hình ảnh: The fox collapses onto its knees on wet grass.

Cảnh 5 (0:40 – 0:50): Bước ngoặt
Voiceover: \"You just need to put the bag down.\"
Hình ảnh: Stones turn into glowing golden fireflies in sunlight.

Cảnh 6 (0:50 – 1:00): Kết
Voiceover: \"Let go of what is weighing you down today.\"
Hình ảnh: The fox runs freely toward a golden sunset.";

    #[test]
    fn isolates_each_vietnamese_screenplay_scene_without_dialogue_bleed() {
        let body = serde_json::json!({ "prompt": FOX_SCRIPT, "duration": 60 });
        let plan = parse_multi_scene_plan(&body, FOX_SCRIPT, 60, &[])
            .expect("valid")
            .expect("must decompose 6 inline scenes");
        assert_eq!(plan.scenes.len(), 6);
        assert_eq!(plan.total_duration, 60);
        assert!(!plan.auto_expanded);

        let lines = [
            "Have you ever wondered",
            "Every time someone hurts you",
            "At first, one stone",
            "Years pass",
            "put the bag down",
            "Let go of what is weighing",
        ];
        for (idx, scene) in plan.scenes.iter().enumerate() {
            assert_eq!(scene.duration, 10);
            assert!(scene.prompt.contains(lines[idx]));
            assert!(scene.prompt.contains("warm golden hour lighting"));
            assert!(scene.prompt.contains("Giọng nam trầm ấm, chậm rãi"));
            assert!(!scene.prompt.contains("Why You Always Feel Tired"));
            for (other_idx, other_line) in lines.iter().enumerate() {
                if other_idx != idx {
                    assert!(!scene.prompt.contains(other_line));
                }
            }
        }
    }

    #[test]
    fn respects_explicit_10s_single_clip_duration_and_supports_omitted_duration() {
        let two = "Scene 1 (0:00 - 0:10): Fox walks.\nScene 2 (0:10 - 0:20): Fox rests.";
        let single = serde_json::json!({ "prompt": two, "duration": 10 });
        assert!(parse_multi_scene_plan(&single, two, 10, &[])
            .expect("ok")
            .is_none());

        let auto_body = serde_json::json!({ "prompt": two });
        let plan = parse_multi_scene_plan(&auto_body, two, 5, &[])
            .expect("ok")
            .expect("2 scenes");
        assert_eq!(plan.scenes.len(), 2);
        assert_eq!(plan.total_duration, 20);
        assert!(plan.scenes[0].prompt.contains("Fox walks."));
        assert!(!plan.scenes[0].prompt.contains("Fox rests."));
    }
}
