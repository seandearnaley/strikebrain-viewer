//! The icons the app draws: the Kit's default set, and those it leaves out.
//! An icon in neither draws nothing, with an error in the log alone, so a
//! test looks for each one the source names.

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

icon_assets!(
    ExtraIcons,
    [
        FileImage,
        FileMusic,
        FilePlay,
        Film,
        FileCode,
        FileSymlink,
        AudioWaveform,
        Headphones,
        Repeat,
        Volume2,
        VolumeX,
        FolderPlus,
        FolderInput,
        FolderUp,
        LayoutGrid,
        List,
        ListFilter,
        ArrowUpDown,
        ChartBarDecreasing,
        Database,
        Sparkles,
        Orbit,
        Compass,
        Lasso,
        Waypoints,
        Hand,
        Pin,
        Layers,
        Image,
        Clipboard,
        BrainCircuit,
        Crop,
        ScanText,
        Scissors,
        Route,
        GitCompareArrows,
        Clock,
        Columns2,
        Link2,
        Lock,
        Maximize2,
        Radio,
        Trash
    ]
);

pub(crate) const BRAND_MARK_PATH: &str = "brand/strikebrain-mark.svg";

const BRAND_MARK_SVG: &[u8] = include_bytes!(
    "../../../brand/Strikebrain-Production-Pack/vectors/Strikebrain-Monochrome-Dark.svg"
);

/// The app's asset source: pass it to `Application::with_assets`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == BRAND_MARK_PATH {
            return Ok(Some(Cow::Borrowed(BRAND_MARK_SVG)));
        }
        match ExtraIcons.load(path)? {
            Some(svg) => Ok(Some(svg)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        if path.is_empty() || BRAND_MARK_PATH.starts_with(path) {
            paths.push(BRAND_MARK_PATH.into());
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use gpui_kit::assets::IconName;

    use super::*;

    /// The source of every module but this one.
    fn source(folder: &Path, text: &mut String) {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                source(&path, text);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && !path.ends_with("assets.rs")
            {
                text.push_str(&std::fs::read_to_string(path).unwrap());
            }
        }
    }

    #[test]
    fn every_icon_the_source_names_loads_and_no_extra_one_is_embedded() {
        let mut text = String::new();
        source(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut text,
        );
        // `IconName::Play`, whatever name the enum was imported under.
        let named: HashSet<&str> = text
            .split(|c: char| !(c.is_alphanumeric() || c == ':'))
            .filter_map(|word| word.rsplit_once("::"))
            .filter(|(owner, _)| {
                ["IconName", "Icons", "AssetIcon"].contains(&owner.rsplit("::").next().unwrap())
            })
            .map(|(_, icon)| icon)
            .collect();
        assert!(named.len() > 50, "the source names {} icons", named.len());

        let extra = ExtraIcons.list("icons/").unwrap();
        for icon in IconName::ALL {
            let (name, path) = (format!("{icon:?}"), icon.path());
            if named.contains(name.as_str()) {
                assert!(AppAssets.load(&path).unwrap().is_some(), "{name} is blank");
            } else {
                assert!(!extra.contains(&path), "nothing draws {name}");
            }
            let twice = extra.contains(&path) && Assets.load(&path).is_ok();
            assert!(!twice, "the Kit has {name}");
        }
    }

    #[test]
    fn lists_the_extra_icons_and_the_default_icons() {
        let paths = AppAssets.list("icons/").unwrap();
        for icon in [IconName::FileSymlink, IconName::Folder] {
            assert!(paths.contains(&icon.path()));
        }
        assert!(AppAssets.load(BRAND_MARK_PATH).unwrap().is_some());
        assert!(
            AppAssets
                .list("brand/")
                .unwrap()
                .contains(&BRAND_MARK_PATH.into())
        );
    }
}
