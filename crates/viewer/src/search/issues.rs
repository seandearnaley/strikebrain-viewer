use std::path::{Path, PathBuf};

use explorer::is_binary_extension;

use super::results::MediaKind;

const BUNDLE_EXTENSIONS: [&str; 13] = [
    "app",
    "appex",
    "bundle",
    "framework",
    "kext",
    "mpkg",
    "photoslibrary",
    "pkg",
    "plugin",
    "xcarchive",
    "xcassets",
    "xcodeproj",
    "xpc",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum IssueSeverity {
    Error,
    Warning,
}

impl IssueSeverity {
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "used by Index Settings Issues tab in STR-142/STR-143"
        )
    )]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Warning => "Warning",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum IssueCategory {
    ReadError,
    Timeout,
    CorruptImage,
    UnsupportedImageFormat,
    UnsupportedAudio,
    UnsupportedVideo,
    TextEncoding,
    FileTooLarge,
    Other,
}

impl IssueCategory {
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "used by Index Settings Issues tab in STR-142/STR-143"
        )
    )]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::ReadError => "Read error",
            Self::Timeout => "Timed out",
            Self::CorruptImage => "Unreadable image",
            Self::UnsupportedImageFormat => "Unsupported image format",
            Self::UnsupportedAudio => "Unsupported audio",
            Self::UnsupportedVideo => "Unsupported video",
            Self::TextEncoding => "Invalid text encoding",
            Self::FileTooLarge => "Over size limit",
            Self::Other => "Decode warning",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "constructed by read_issues for STR-143 Issues tab"
    )
)]
pub(crate) struct IndexIssue {
    pub(crate) root: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) abs_path: PathBuf,
    pub(crate) media_kind: MediaKind,
    pub(crate) severity: IssueSeverity,
    pub(crate) category: IssueCategory,
    pub(crate) summary: String,
    pub(crate) detail: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FolderIssueSummary {
    pub(crate) errors: usize,
    pub(crate) warnings: usize,
}

impl FolderIssueSummary {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by Index Settings folder cards in STR-142")
    )]
    pub(crate) const fn total(self) -> usize {
        self.errors + self.warnings
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by Index Settings folder cards in STR-142")
    )]
    pub(crate) const fn is_empty(self) -> bool {
        self.total() == 0
    }

    pub(crate) const fn record(&mut self, severity: IssueSeverity) {
        match severity {
            IssueSeverity::Error => self.errors += 1,
            IssueSeverity::Warning => self.warnings += 1,
        }
    }
}

#[must_use]
pub(crate) fn is_bundle_dir_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !ext.is_empty()
        && BUNDLE_EXTENSIONS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(ext))
}

#[must_use]
pub(crate) fn is_bundle_rel_path(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    let mut parts = normalized.split('/').peekable();
    while let Some(segment) = parts.next() {
        if parts.peek().is_some() && is_bundle_dir_name(segment) {
            return true;
        }
    }
    false
}

#[must_use]
pub(crate) fn is_routine_skip_reason(reason: &str) -> bool {
    let trimmed = reason.trim();
    trimmed.eq_ignore_ascii_case("Unsupported binary file")
        || trimmed.eq_ignore_ascii_case("Empty text file")
        || trimmed.eq_ignore_ascii_case("Empty text seed file")
        || trimmed.eq_ignore_ascii_case("Empty audio file")
        || trimmed.contains("Unsupported binary file")
}

#[must_use]
pub(crate) fn should_ignore_stored_failure(rel_path: &str, reason: &str) -> bool {
    if is_routine_skip_reason(reason) || is_bundle_rel_path(rel_path) {
        return true;
    }
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    ext.eq_ignore_ascii_case("svg") || is_binary_extension(ext)
}

#[must_use]
pub(crate) fn classify_issue(
    kind: MediaKind,
    raw_reason: &str,
) -> (IssueSeverity, IssueCategory, String) {
    let lower = raw_reason.to_ascii_lowercase();
    if lower.contains("permission denied") || lower.contains("operation not permitted") {
        return (
            IssueSeverity::Error,
            IssueCategory::ReadError,
            "Permission denied".into(),
        );
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return (
            IssueSeverity::Error,
            IssueCategory::Timeout,
            "Timed out while indexing".into(),
        );
    }
    if lower.contains("no longer readable")
        || lower.contains("no longer a regular file")
        || lower.contains("no such file")
        || lower.contains("input/output error")
        || lower.contains("broken pipe")
        || lower.contains("connection refused")
        || lower.contains("failed to read")
    {
        return (
            IssueSeverity::Error,
            IssueCategory::ReadError,
            "Couldn't read file".into(),
        );
    }
    if lower.contains("exceeds") || lower.contains("too large") || lower.contains("size limit") {
        return (
            IssueSeverity::Warning,
            IssueCategory::FileTooLarge,
            "Exceeds indexing size limit".into(),
        );
    }
    if lower.contains("utf-8") || lower.contains("utf8") {
        return (
            IssueSeverity::Warning,
            IssueCategory::TextEncoding,
            "Not valid UTF-8 text".into(),
        );
    }
    match kind {
        MediaKind::Image => {
            if lower.contains("color type")
                || lower.contains("does not support")
                || lower.contains("unsupported")
            {
                (
                    IssueSeverity::Warning,
                    IssueCategory::UnsupportedImageFormat,
                    "Unsupported image format".into(),
                )
            } else {
                (
                    IssueSeverity::Warning,
                    IssueCategory::CorruptImage,
                    "Unreadable or corrupt image".into(),
                )
            }
        }
        MediaKind::Video => (
            IssueSeverity::Warning,
            IssueCategory::UnsupportedVideo,
            "Unsupported or unreadable video".into(),
        ),
        MediaKind::Audio => (
            IssueSeverity::Warning,
            IssueCategory::UnsupportedAudio,
            "Unsupported or unreadable audio".into(),
        ),
        MediaKind::Text => (
            IssueSeverity::Warning,
            IssueCategory::Other,
            concise_summary(raw_reason),
        ),
    }
}

#[must_use]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by SQLite read_issues for STR-143")
)]
pub(crate) fn build_issue(
    root: &Path,
    rel_path: String,
    media_kind: MediaKind,
    raw_reason: String,
) -> IndexIssue {
    let (severity, category, summary) = classify_issue(media_kind, &raw_reason);
    IndexIssue {
        root: root.to_path_buf(),
        abs_path: root.join(&rel_path),
        rel_path,
        media_kind,
        severity,
        category,
        summary,
        detail: raw_reason,
    }
}

#[must_use]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by Copy Report in STR-143 Issues tab")
)]
pub(crate) fn format_issue_report(issues: &[IndexIssue]) -> String {
    let mut out = String::new();
    for issue in issues {
        out.push_str(issue.severity.label());
        out.push('\t');
        out.push_str(issue.category.label());
        out.push('\t');
        out.push_str(&issue.abs_path.display().to_string());
        out.push('\t');
        out.push_str(&issue.detail);
        out.push('\n');
    }
    out
}

fn concise_summary(raw: &str) -> String {
    let first = raw.lines().next().unwrap_or(raw).trim();
    if first.is_empty() {
        return "Couldn't index file".into();
    }
    if first.len() > 80 {
        let end = first.floor_char_boundary(80);
        format!("{}…", first.get(..end).unwrap_or(first).trim_end())
    } else {
        first.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_and_routine_skip_detection_filters_system_noise() {
        assert!(is_bundle_dir_name("Slay the Spire.app"));
        assert!(is_bundle_dir_name("CoreAudio.framework"));
        assert!(is_bundle_dir_name("Installer.PKG"));
        assert!(!is_bundle_dir_name("app"));
        assert!(!is_bundle_dir_name("STABLE_WORK"));

        assert!(is_bundle_rel_path(
            "Slay the Spire.app/Contents/Resources/shortcut.icns"
        ));
        assert!(is_bundle_rel_path(
            "virus_pkg/Additional_Items.pkg/Payload/Virus.tiff"
        ));
        assert!(!is_bundle_rel_path("Downloads/installer.pkg"));
        assert!(!is_bundle_rel_path("Diagrams/diagram (1).png"));

        assert!(is_routine_skip_reason("Unsupported binary file"));
        assert!(is_routine_skip_reason("Empty text file"));
        assert!(is_routine_skip_reason("Empty audio file"));
        assert!(!is_routine_skip_reason(
            "Identify image format: The image format could not be determined"
        ));

        assert!(should_ignore_stored_failure(
            "sean.streamdeckprofile",
            "Unsupported binary file"
        ));
        assert!(should_ignore_stored_failure(
            "Slay the Spire.app/Contents/Info.plist",
            "Some error"
        ));
        assert!(!should_ignore_stored_failure(
            "Diagrams/diagram (1).png",
            "Identify image format: The image format could not be determined"
        ));
    }

    #[test]
    fn issue_classification_separates_errors_from_media_warnings() {
        let (sev, cat, summary) = classify_issue(
            MediaKind::Image,
            "Identify image format: The image format could not be determined",
        );
        assert_eq!(sev, IssueSeverity::Warning);
        assert_eq!(cat, IssueCategory::CorruptImage);
        assert_eq!(summary, "Unreadable or corrupt image");

        let (sev, cat, _) = classify_issue(
            MediaKind::Image,
            "The encoder or decoder for Tiff does not support the color type `Unknown(0)`",
        );
        assert_eq!(sev, IssueSeverity::Warning);
        assert_eq!(cat, IssueCategory::UnsupportedImageFormat);

        let (sev, cat, _) = classify_issue(
            MediaKind::Video,
            "probe video container: unsupported feature: core (probe): no suitable format reader found",
        );
        assert_eq!(sev, IssueSeverity::Warning);
        assert_eq!(cat, IssueCategory::UnsupportedVideo);

        let (sev, cat, summary) =
            classify_issue(MediaKind::Text, "Permission denied (os error 13)");
        assert_eq!(sev, IssueSeverity::Error);
        assert_eq!(cat, IssueCategory::ReadError);
        assert_eq!(summary, "Permission denied");

        let (sev, cat, _) = classify_issue(MediaKind::Video, "ffmpeg timed out after 30s");
        assert_eq!(sev, IssueSeverity::Error);
        assert_eq!(cat, IssueCategory::Timeout);

        let (sev, cat, _) = classify_issue(MediaKind::Text, "stream did not contain valid UTF-8");
        assert_eq!(sev, IssueSeverity::Warning);
        assert_eq!(cat, IssueCategory::TextEncoding);
    }

    #[test]
    fn report_formatter_produces_tab_separated_lines() {
        let issue = build_issue(
            Path::new("/tmp/downloads"),
            "broken.png".into(),
            MediaKind::Image,
            "bad header".into(),
        );
        let report = format_issue_report(&[issue]);
        assert!(report.contains("Warning\tUnreadable image\t"));
        assert!(report.contains("broken.png\tbad header\n"));
    }
}
