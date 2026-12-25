use serde::{Deserialize, Serialize};

use super::results::MediaKind;

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "per-folder enabled switch plus four independent modality flags matching state.json"
)]
pub struct FolderIndexPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub images: bool,
    #[serde(default = "default_true")]
    pub audio: bool,
    #[serde(default = "default_true")]
    pub video: bool,
    #[serde(default = "default_true")]
    pub text: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_subfolders: Vec<String>,
}

impl Default for FolderIndexPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            images: true,
            audio: true,
            video: true,
            text: true,
            excluded_subfolders: Vec::new(),
        }
    }
}

impl FolderIndexPolicy {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.enabled
            && self.images
            && self.audio
            && self.video
            && self.text
            && self.excluded_subfolders.is_empty()
    }

    #[must_use]
    pub(crate) const fn includes_kind(&self, kind: MediaKind) -> bool {
        match kind {
            MediaKind::Image => self.images,
            MediaKind::Audio => self.audio,
            MediaKind::Video => self.video,
            MediaKind::Text => self.text,
        }
    }

    pub(crate) const fn set_kind(&mut self, kind: MediaKind, on: bool) {
        match kind {
            MediaKind::Image => self.images = on,
            MediaKind::Audio => self.audio = on,
            MediaKind::Video => self.video = on,
            MediaKind::Text => self.text = on,
        }
    }

    #[must_use]
    pub const fn any_kind_enabled(&self) -> bool {
        self.images || self.audio || self.video || self.text
    }

    #[must_use]
    pub fn normalize_rel(raw: &str) -> Option<String> {
        let replaced = raw.replace('\\', "/");
        let mut parts = Vec::new();
        for segment in replaced.split('/') {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                return None;
            }
            parts.push(segment);
        }
        (!parts.is_empty()).then(|| parts.join("/"))
    }

    #[must_use]
    pub fn excluding_ancestor(&self, rel: &str) -> Option<&str> {
        if self.excluded_subfolders.is_empty() {
            return None;
        }
        let normalized = rel.replace('\\', "/");
        let trimmed = normalized.trim_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        self.excluded_subfolders
            .iter()
            .find(|excl| {
                trimmed == excl.as_str()
                    || trimmed
                        .strip_prefix(excl.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .map(String::as_str)
    }

    #[must_use]
    pub fn is_excluded_rel(&self, rel: &str) -> bool {
        self.excluding_ancestor(rel).is_some()
    }

    pub fn exclude_subfolder(&mut self, rel: &str) -> bool {
        let Some(clean) = Self::normalize_rel(rel) else {
            return false;
        };
        if self.is_excluded_rel(&clean) {
            return false;
        }
        self.excluded_subfolders.retain(|existing| {
            !existing
                .strip_prefix(clean.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        });
        self.excluded_subfolders.push(clean);
        self.excluded_subfolders.sort();
        true
    }

    pub fn include_subfolder(&mut self, rel: &str) -> bool {
        let Some(clean) = Self::normalize_rel(rel) else {
            return false;
        };
        let before = self.excluded_subfolders.len();
        self.excluded_subfolders
            .retain(|existing| existing != &clean);
        self.excluded_subfolders.len() != before
    }

    #[must_use]
    pub fn sanitized(mut self) -> Self {
        let raw = std::mem::take(&mut self.excluded_subfolders);
        for item in raw {
            let _added = self.exclude_subfolder(&item);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_enables_all_modalities_and_matches_is_default() {
        let mut policy = FolderIndexPolicy::default();
        assert!(policy.is_default());
        assert!(policy.any_kind_enabled());
        for kind in [
            MediaKind::Image,
            MediaKind::Audio,
            MediaKind::Video,
            MediaKind::Text,
        ] {
            assert!(policy.includes_kind(kind));
        }
        policy.set_kind(MediaKind::Text, false);
        assert!(!policy.is_default());
        assert!(!policy.includes_kind(MediaKind::Text));
        assert!(policy.includes_kind(MediaKind::Image));
    }

    #[test]
    fn subfolder_exclusions_normalize_deduplicate_and_collapse_descendants() {
        let mut policy = FolderIndexPolicy::default();
        assert!(policy.exclude_subfolder("CLASSIC/SteamLibrary/steamapps"));
        assert!(policy.exclude_subfolder("/CLASSIC\\SteamLibrary/"));
        assert_eq!(policy.excluded_subfolders, ["CLASSIC/SteamLibrary"]);
        assert!(!policy.exclude_subfolder("CLASSIC/SteamLibrary/common"));
        assert!(!policy.exclude_subfolder("../escape"));
        assert!(!policy.exclude_subfolder(""));

        assert!(policy.is_excluded_rel("CLASSIC/SteamLibrary"));
        assert!(policy.is_excluded_rel("CLASSIC/SteamLibrary/game.png"));
        assert_eq!(
            policy.excluding_ancestor("CLASSIC/SteamLibrary/steamapps/common"),
            Some("CLASSIC/SteamLibrary")
        );
        assert_eq!(
            policy.excluding_ancestor("CLASSIC/SteamLibrary2/game.png"),
            None
        );
        assert!(!policy.is_excluded_rel("CLASSIC/SteamLibrary2/game.png"));
        assert!(!policy.is_excluded_rel("CLASSIC/STABLE_WORK/img.png"));

        assert!(policy.include_subfolder("CLASSIC/SteamLibrary"));
        assert_eq!(policy.excluded_subfolders, Vec::<String>::new());
        assert!(policy.is_default());
    }

    #[test]
    fn serde_round_trip_omits_empty_exclusions_and_sanitizes_on_load() {
        let raw = r#"{"enabled":true,"text":false,"excluded_subfolders":["a/b/c","a/b","../bad"]}"#;
        let parsed: FolderIndexPolicy = serde_json::from_str(raw).unwrap();
        let clean = parsed.sanitized();
        assert!(clean.enabled);
        assert!(clean.images);
        assert!(clean.audio);
        assert!(clean.video);
        assert!(!clean.text);
        assert_eq!(clean.excluded_subfolders, ["a/b"]);
    }
}
