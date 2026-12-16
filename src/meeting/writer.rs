use anyhow::{Context, Result};
use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MEETING_SCHEMA: &str = "koe.meeting.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaker {
    Me,
    Others,
}

impl Speaker {
    pub fn label_ja(self) -> &'static str {
        match self {
            Speaker::Me => "自分",
            Speaker::Others => "相手",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingSegment {
    pub seq: u64,
    pub speaker: Speaker,
    pub start_sec: f64,
    pub end_sec: f64,
    pub raw_text: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingMeta {
    pub schema: String,
    pub id: String,
    pub started_at: ZonedDateTime,
    pub ended_at: ZonedDateTime,
    pub duration_sec: u64,
    pub source_app: String,
    pub title: String,
    pub language: String,
    pub stt_engine: String,
    pub dictionary_applied: bool,
    pub segment_count: usize,
    pub status: String,
    pub raw_log: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingSummary {
    pub path: PathBuf,
    pub id: String,
    pub title: String,
    pub started_at: String,
    pub source_app: String,
    pub duration_sec: u64,
    pub segment_count: usize,
}

/// Sanitize a free-form title or app name into a safe filename slug.
pub fn sanitize_slug(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.trim().chars() {
        let keep = ch.is_ascii_alphanumeric()
            || ch == '-'
            || ch == '_'
            || (!ch.is_ascii() && ch.is_alphanumeric());
        if keep {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.chars().count() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches(['-', '_']);
    if trimmed.is_empty() {
        "manual".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Format an elapsed duration in seconds as `MM:SS` (or `HH:MM:SS` when >= 1 hour).
pub fn format_timestamp(sec: f64) -> String {
    let total = sec.max(0.0).floor() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, mins, secs)
    } else {
        format!("{:02}:{:02}", mins, secs)
    }
}

/// Build the meeting ID and Markdown filename from start time and slug.
pub fn build_meeting_id_and_filename(started_at: &ZonedDateTime, slug: &str) -> (String, String) {
    let safe_slug = sanitize_slug(slug);
    let id = format!("{}_{}", started_at.strftime("%Y-%m-%dT%H%M%S"), safe_slug);
    let filename = format!("{}_{}.md", started_at.strftime("%Y-%m-%d_%H%M"), safe_slug);
    (id, filename)
}

/// Append a single transcribed segment to the JSONL log file.
pub fn append_segment(log_path: &Path, segment: &MeetingSegment) -> Result<()> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating meeting logs directory {}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("opening meeting log {}", log_path.display()))?;
    let line = serde_json::to_string(segment).context("serializing meeting segment")?;
    writeln!(file, "{}", line)
        .with_context(|| format!("writing meeting segment to {}", log_path.display()))?;
    file.flush()
        .with_context(|| format!("flushing meeting log {}", log_path.display()))?;
    Ok(())
}

/// Load segments from a JSONL log file (skipping corrupt lines gracefully).
#[allow(dead_code)]
pub fn load_segments(log_path: &Path) -> Result<Vec<MeetingSegment>> {
    if !log_path.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(log_path)
        .with_context(|| format!("reading meeting log {}", log_path.display()))?;
    let mut segments = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<MeetingSegment>(trimmed) {
            Ok(seg) => segments.push(seg),
            Err(e) => tracing::warn!("Skipping corrupt meeting segment line: {}", e),
        }
    }
    Ok(segments)
}

/// Sort segments chronologically by start_sec, breaking ties with sequence number.
pub fn sort_segments(segments: &mut [MeetingSegment]) {
    segments.sort_by(|a, b| {
        a.start_sec
            .total_cmp(&b.start_sec)
            .then_with(|| a.seq.cmp(&b.seq))
    });
}

fn yaml_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "");
    format!("\"{}\"", escaped)
}

/// Render YAML frontmatter + Markdown transcript for human and agent consumption.
pub fn render_markdown(meta: &MeetingMeta, segments: &[MeetingSegment]) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("schema: {}\n", meta.schema));
    out.push_str(&format!("id: {}\n", yaml_quote(&meta.id)));
    out.push_str(&format!(
        "started_at: {}\n",
        crate::timefmt::rfc3339(&meta.started_at)
    ));
    out.push_str(&format!(
        "ended_at: {}\n",
        crate::timefmt::rfc3339(&meta.ended_at)
    ));
    out.push_str(&format!("duration_sec: {}\n", meta.duration_sec));
    out.push_str(&format!("source_app: {}\n", yaml_quote(&meta.source_app)));
    out.push_str(&format!("title: {}\n", yaml_quote(&meta.title)));
    out.push_str(&format!("language: {}\n", yaml_quote(&meta.language)));
    out.push_str(&format!("stt_engine: {}\n", yaml_quote(&meta.stt_engine)));
    out.push_str(&format!(
        "dictionary_applied: {}\n",
        meta.dictionary_applied
    ));
    out.push_str(&format!("segment_count: {}\n", meta.segment_count));
    out.push_str(&format!("status: {}\n", yaml_quote(&meta.status)));
    out.push_str(&format!(
        "raw_log: {}\n",
        yaml_quote(&meta.raw_log.display().to_string())
    ));
    out.push_str("---\n\n");

    out.push_str(&format!("# {}\n\n", meta.title));
    out.push_str("## 文字起こし\n\n");

    let mut wrote_any = false;
    for seg in segments {
        let text = seg.text.trim();
        if text.is_empty() {
            continue;
        }
        let ts = format_timestamp(seg.start_sec);
        let single_line = text.replace('\n', " ");
        out.push_str(&format!(
            "- [{}] **{}**: {}\n",
            ts,
            seg.speaker.label_ja(),
            single_line
        ));
        wrote_any = true;
    }

    if !wrote_any {
        out.push_str("_（発話は検出されませんでした）_\n");
    }

    out
}

/// Atomically write the Markdown file to `output_dir`.
/// If `filename` already exists, appends a numeric suffix to avoid overwriting.
pub fn write_markdown_atomic(output_dir: &Path, filename: &str, content: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(output_dir)
        .with_context(|| format!("creating meeting output directory {}", output_dir.display()))?;

    let target = unique_target_path(output_dir, filename);
    let tmp_name = format!(
        ".{}.tmp-{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meeting.md"),
        std::process::id()
    );
    let tmp_path = output_dir.join(tmp_name);

    {
        let mut f = std::fs::File::create(&tmp_path)
            .with_context(|| format!("creating temp markdown {}", tmp_path.display()))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("writing temp markdown {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing temp markdown {}", tmp_path.display()))?;
    }

    std::fs::rename(&tmp_path, &target).with_context(|| {
        format!(
            "renaming temp markdown {} to {}",
            tmp_path.display(),
            target.display()
        )
    })?;

    Ok(target)
}

fn unique_target_path(output_dir: &Path, filename: &str) -> PathBuf {
    let initial = output_dir.join(filename);
    if !initial.exists() {
        return initial;
    }
    let stem = filename.strip_suffix(".md").unwrap_or(filename);
    for idx in 2..=999 {
        let candidate = output_dir.join(format!("{}-{}.md", stem, idx));
        if !candidate.exists() {
            return candidate;
        }
    }
    output_dir.join(format!("{}-{}.md", stem, uuid::Uuid::new_v4()))
}

fn unquote_yaml(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        inner
            .replace("\\\"", "\"")
            .replace("\\n", "\n")
            .replace("\\\\", "\\")
    } else if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parse a `koe.meeting.v1` YAML frontmatter block into a `MeetingSummary`.
pub fn parse_meeting_summary(path: &Path, content: &str) -> Option<MeetingSummary> {
    let rest = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---")?;
    let frontmatter = &rest[..end];

    let mut schema = None;
    let mut id = None;
    let mut title = None;
    let mut started_at = None;
    let mut source_app = None;
    let mut duration_sec = 0u64;
    let mut segment_count = 0usize;

    for line in frontmatter.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "schema" => schema = Some(unquote_yaml(val)),
            "id" => id = Some(unquote_yaml(val)),
            "title" => title = Some(unquote_yaml(val)),
            "started_at" => started_at = Some(unquote_yaml(val)),
            "source_app" => source_app = Some(unquote_yaml(val)),
            "duration_sec" => duration_sec = val.parse().unwrap_or(0),
            "segment_count" => segment_count = val.parse().unwrap_or(0),
            _ => {}
        }
    }

    if schema.as_deref() != Some(MEETING_SCHEMA) {
        return None;
    }

    Some(MeetingSummary {
        path: path.to_path_buf(),
        id: id?,
        title: title.unwrap_or_default(),
        started_at: started_at?,
        source_app: source_app.unwrap_or_else(|| "manual".to_string()),
        duration_sec,
        segment_count,
    })
}

/// List saved Koe meeting Markdown files in `output_dir`, newest first.
pub fn list_meetings(output_dir: &Path, limit: Option<usize>) -> Result<Vec<MeetingSummary>> {
    if !output_dir.exists() {
        return Ok(Vec::new());
    }

    let mut summaries = Vec::new();
    for entry in std::fs::read_dir(output_dir)
        .with_context(|| format!("reading meeting directory {}", output_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&path) {
            if let Some(summary) = parse_meeting_summary(&path, &content) {
                summaries.push(summary);
            }
        }
    }

    summaries.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| b.path.cmp(&a.path))
    });

    if let Some(n) = limit {
        summaries.truncate(n);
    }
    Ok(summaries)
}

/// Return the most recent saved Koe meeting in `output_dir`.
pub fn latest_meeting(output_dir: &Path) -> Result<Option<MeetingSummary>> {
    Ok(list_meetings(output_dir, Some(1))?.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::{civil, tz::TimeZone};

    #[test]
    fn test_sanitize_slug() {
        assert_eq!(sanitize_slug("Google Chrome"), "google-chrome");
        assert_eq!(sanitize_slug("週次定例: Koe 設計"), "週次定例-koe-設計");
        assert_eq!(sanitize_slug("   ///   "), "manual");
    }

    #[test]
    fn test_format_timestamp() {
        assert_eq!(format_timestamp(0.0), "00:00");
        assert_eq!(format_timestamp(74.9), "01:14");
        assert_eq!(format_timestamp(3665.2), "01:01:05");
    }

    #[test]
    fn test_sort_segments_chronological() {
        let mut segs = vec![
            MeetingSegment {
                seq: 2,
                speaker: Speaker::Others,
                start_sec: 28.0,
                end_sec: 32.0,
                raw_text: "相手".into(),
                text: "相手".into(),
            },
            MeetingSegment {
                seq: 1,
                speaker: Speaker::Me,
                start_sec: 14.0,
                end_sec: 18.0,
                raw_text: "自分".into(),
                text: "自分".into(),
            },
        ];
        sort_segments(&mut segs);
        assert_eq!(segs[0].speaker, Speaker::Me);
        assert_eq!(segs[1].speaker, Speaker::Others);
    }

    #[test]
    fn test_render_write_and_list_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("koe-meeting-writer-{}", uuid::Uuid::new_v4()));
        let logs_dir = tmp.join("logs");
        let out_dir = tmp.join("meetings");

        // A fixed +09:00 zone keeps the expected text independent of the machine's zone.
        let zone = TimeZone::fixed(jiff::tz::offset(9));
        let started = civil::date(2026, 11, 29)
            .at(14, 0, 12, 0)
            .to_zoned_datetime(zone.clone())
            .unwrap();
        let ended = civil::date(2026, 11, 29)
            .at(14, 10, 12, 0)
            .to_zoned_datetime(zone)
            .unwrap();
        let (id, filename) = build_meeting_id_and_filename(&started, "google-chrome");
        assert_eq!(id, "2026-11-29T140012_google-chrome");
        assert_eq!(filename, "2026-11-29_1400_google-chrome.md");
        let log_path = logs_dir.join(format!("{}.jsonl", id));

        let seg1 = MeetingSegment {
            seq: 1,
            speaker: Speaker::Me,
            start_sec: 14.2,
            end_sec: 19.0,
            raw_text: "ラストで書く".into(),
            text: "Rustで書く".into(),
        };
        let seg2 = MeetingSegment {
            seq: 2,
            speaker: Speaker::Others,
            start_sec: 28.5,
            end_sec: 31.0,
            raw_text: "了解です".into(),
            text: "了解です".into(),
        };
        append_segment(&log_path, &seg1).unwrap();
        append_segment(&log_path, &seg2).unwrap();
        let loaded = load_segments(&log_path).unwrap();
        assert_eq!(loaded.len(), 2);

        let meta = MeetingMeta {
            schema: MEETING_SCHEMA.to_string(),
            id: id.clone(),
            started_at: started,
            ended_at: ended,
            duration_sec: 600,
            source_app: "google-chrome".to_string(),
            title: "Koe: 設計レビュー".to_string(),
            language: "ja".to_string(),
            stt_engine: "whisper_local".to_string(),
            dictionary_applied: true,
            segment_count: loaded.len(),
            status: "completed".to_string(),
            raw_log: log_path.clone(),
        };
        let md = render_markdown(&meta, &loaded);
        assert!(md.contains("schema: koe.meeting.v1"));
        assert!(md.contains("\nstarted_at: 2026-11-29T14:00:12+09:00\n"));
        assert!(md.contains("\nended_at: 2026-11-29T14:10:12+09:00\n"));
        assert!(md.contains("- [00:14] **自分**: Rustで書く"));
        assert!(md.contains("- [00:28] **相手**: 了解です"));

        let saved_path = write_markdown_atomic(&out_dir, &filename, &md).unwrap();
        assert!(saved_path.exists());

        // Non-koe markdown file should be ignored by list_meetings.
        std::fs::write(out_dir.join("notes.md"), "# Random note\n").unwrap();

        let listed = list_meetings(&out_dir, Some(10)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].started_at, "2026-11-29T14:00:12+09:00");
        assert_eq!(listed[0].title, "Koe: 設計レビュー");
        assert_eq!(listed[0].segment_count, 2);

        let latest = latest_meeting(&out_dir).unwrap().unwrap();
        assert_eq!(latest.path, saved_path);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
