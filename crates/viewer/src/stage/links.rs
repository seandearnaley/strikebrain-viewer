//! In-app Markdown navigation. Resolve URLs against the document that was
//! clicked, and only pass local filesystem paths to the viewer.
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use gpui_kit::{AppContext as _, Context, ListOffset, PromptLevel, Task, Window};
use markdown::mdast::Node;
use percent_encoding::percent_decode_str;
use url::Url;

use super::text::is_web_or_mail;
use super::{Content, Stage};

fn destination(source: &Path, href: &str) -> Option<(PathBuf, Option<String>)> {
    let document = Url::from_file_path(source).ok()?;
    let url = document.join(href).ok()?;
    // On a Windows share the document's own address has a host: its server.
    // A link never leads to another one.
    let elsewhere = |host| host != "localhost" && Some(host) != document.host_str();
    if url.scheme() != "file" || url.host_str().is_some_and(elsewhere) {
        return None;
    }
    let path = url.to_file_path().ok()?;
    #[cfg(windows)]
    if !same_windows_prefix(source, &path) {
        return None;
    }
    let fragment = url
        .fragment()
        .filter(|f| !f.is_empty())
        .map(|f| percent_decode_str(f).decode_utf8_lossy().into_owned());
    Some((path, fragment))
}

/// Keeps local Markdown links on the same Windows drive or UNC share.
#[cfg(windows)]
fn same_windows_prefix(source: &Path, target: &Path) -> bool {
    use std::path::{Component, Prefix};
    fn prefix(path: &Path) -> Option<Prefix<'_>> {
        match path.components().next() {
            Some(Component::Prefix(p)) => Some(p.kind()),
            _ => None,
        }
    }
    match (prefix(source), prefix(target)) {
        (
            Some(Prefix::Disk(a) | Prefix::VerbatimDisk(a)),
            Some(Prefix::Disk(b) | Prefix::VerbatimDisk(b)),
        ) => a.eq_ignore_ascii_case(&b),
        (
            Some(Prefix::UNC(sa, sha) | Prefix::VerbatimUNC(sa, sha)),
            Some(Prefix::UNC(sb, shb) | Prefix::VerbatimUNC(sb, shb)),
        ) => sa.eq_ignore_ascii_case(sb) && sha.eq_ignore_ascii_case(shb),
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

pub(super) struct FollowedLink {
    source: PathBuf,
    _task: Task<Result<()>>,
}

impl Stage {
    pub(super) fn follow_address(
        &mut self,
        source: &Path,
        address: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_web_or_mail(address) {
            cx.open_url(address);
        } else {
            self.follow_link(source, address, window, cx);
        }
    }

    pub(super) fn follow_link(
        &mut self,
        source: &Path,
        href: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((path, fragment)) = destination(source, href) else {
            return;
        };
        // A document can remain on screen while another is loading.
        if self.asked_file_path(cx).as_deref() != Some(source) {
            return;
        }
        self.link = None;
        self.section = None;
        if let Some(file) = self
            .state
            .read(cx)
            .explorer()
            .and_then(|e| e.tree().find_abs(&path).map(|id| e.tree().is_file(id)))
        {
            if self.quick_view && !file {
                cx.emit(super::PromotePath(path));
            } else {
                self.state
                    .update(cx, |s, cx| s.follow_document(path, file, fragment, cx));
            }
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            let target = cx
                .background_spawn(async move {
                    let absolute = explorer::canonical(&path)?;
                    let metadata = std::fs::metadata(&absolute)?;
                    if !metadata.is_dir() && !metadata.is_file() {
                        return Err(std::io::Error::other(
                            "The link does not point to a file or folder.",
                        ));
                    }
                    Ok((absolute, metadata.is_file()))
                })
                .await;
            this.update_in(cx, |this, window, cx| match target {
                Ok((path, file)) => {
                    if this.quick_view && !file {
                        cx.emit(super::PromotePath(path));
                    } else {
                        this.state
                            .update(cx, |s, cx| s.follow_document(path, file, fragment, cx));
                    }
                }
                Err(err) => drop(window.prompt(
                    PromptLevel::Warning,
                    "Couldn't open link",
                    Some(&err.to_string()),
                    &["OK"],
                    cx,
                )),
            })
        });
        self.link = Some(FollowedLink {
            source: source.to_owned(),
            _task: task,
        });
    }

    pub(super) fn drop_link_if_its_document_was_left(
        &mut self,
        asked: super::Asked,
        cx: &Context<Self>,
    ) {
        if let Some(link) = &self.link
            && (asked.mode != super::StageMode::File
                || self.asked_file_path(cx).as_ref() != Some(&link.source))
        {
            self.link = None;
        }
    }

    fn asked_file_path(&self, cx: &Context<Self>) -> Option<PathBuf> {
        let (explorer, id) = self.state.read(cx).current_node()?;
        Some(explorer.tree().abs_path(id))
    }

    /// The text view parses asynchronously. Match the rendered revision to
    /// the source before translating the heading's byte range into a scroll.
    pub(super) fn reveal_fragment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Content::Pdf(file) = &self.content
            && self.asked_file_path(cx).as_deref() == Some(file.path.as_ref())
        {
            let section = self.state.read(cx).fragment().map(str::to_owned);
            self.pdf.update(cx, |pdf, cx| pdf.reveal(section, cx));
        }
        let Content::Markdown(file) = &self.content else {
            self.section = None;
            return;
        };
        let Some(fragment) = self.state.read(cx).fragment() else {
            if self
                .section
                .take()
                .is_some_and(|(path, _)| path == file.path)
            {
                self.text_views.markdown.update(cx, |view, cx| {
                    view.list_state().scroll_to(ListOffset::default());
                    cx.notify();
                });
            }
            return;
        };
        if self
            .section
            .as_ref()
            .is_some_and(|(path, section)| *path == file.path && section == fragment)
        {
            return;
        }
        if self.asked_file_path(cx).as_deref() != Some(file.path.as_ref()) {
            return;
        }
        let rendered = self.text_views.markdown.read(cx).rendered_text();
        if rendered.source() != self.text_views.markdown_source.as_ref() {
            return;
        }
        let fragment = fragment.to_owned();
        self.section = Some((Arc::clone(&file.path), fragment.clone()));
        let source = self.text_views.markdown_source.clone();
        let target = Arc::clone(&file.path);
        self.heading_task = Some(cx.spawn_in(window, async move |this, cx| {
            let search = fragment.clone();
            let (source, range) = cx
                .background_spawn(async move {
                    let range = heading(&source, &search);
                    (source, range)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.section.as_ref() != Some(&(target, fragment.clone())) {
                    return;
                }
                let rendered = this.text_views.markdown.read(cx).rendered_text();
                if rendered.source() != source.as_ref() {
                    return;
                }
                if let Some(range) = range.and_then(|range| rendered.range_for_source(range)) {
                    this.text_views
                        .markdown
                        .update(cx, |view, cx| view.reveal_range(range, cx))
                        .expect("the range belongs to this rendered Markdown revision");
                } else {
                    drop(window.prompt(
                        PromptLevel::Info,
                        "Heading not found",
                        Some(&fragment),
                        &["OK"],
                        cx,
                    ));
                }
            })
        }));
    }
}

/// Match rendered heading text, including duplicate-heading suffixes. The
/// parser's source positions distinguish headings from identical body text.
fn heading(source: &str, fragment: &str) -> Option<Range<usize>> {
    let target = fragment.to_lowercase();
    let doc = markdown::to_mdast(source, &markdown::ParseOptions::gfm()).ok()?;
    let mut stack = vec![&doc];
    let mut seen = HashSet::new();
    while let Some(node) = stack.pop() {
        if matches!(node, Node::Heading(_)) {
            let base: String = node
                .to_string()
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect();
            let mut slug = base.clone();
            let mut n = 0;
            while !seen.insert(slug.clone()) {
                n += 1;
                slug = format!("{base}-{n}");
            }
            if slug == target {
                let pos = node.position()?;
                return Some(pos.start.offset..pos.end.offset);
            }
        }
        if let Some(children) = node.children() {
            stack.extend(children.iter().rev());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;

    use super::*;
    use crate::testing::{node_at, open_app};
    use crate::{AppState, Session};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Meanwhile {
        TheFolderIsRefreshed,
        AnotherDocumentIsOpened,
        TheDocumentIsOpenedAgain,
        SearchIsOpened,
    }

    const LONGEST_ORDER: usize = 3;

    fn every_order() -> Vec<Vec<Meanwhile>> {
        use Meanwhile::{
            AnotherDocumentIsOpened, SearchIsOpened, TheDocumentIsOpenedAgain, TheFolderIsRefreshed,
        };
        let mut orders = vec![vec![]];
        let mut from = 0;
        for _ in 0..LONGEST_ORDER {
            let longest = orders[from..].to_vec();
            from = orders.len();
            for order in longest {
                for next in [
                    TheFolderIsRefreshed,
                    AnotherDocumentIsOpened,
                    TheDocumentIsOpenedAgain,
                    SearchIsOpened,
                ] {
                    let longer = [&*order, &[next]].concat();
                    if longer.len() < LONGEST_ORDER || !longer.contains(&SearchIsOpened) {
                        orders.push(longer);
                    }
                }
            }
        }
        orders
    }

    #[gpui_kit::test]
    fn a_clicked_link_opens_unless_its_document_was_left_first(cx: &mut TestAppContext) {
        let orders = every_order();
        assert_eq!(orders.len(), 1 + 4 + 16 + 27);
        for order in orders {
            let files = tempfile::tempdir().unwrap();
            let root = explorer::canonical(files.path()).unwrap();
            std::fs::create_dir(root.join("open")).unwrap();
            let [clicked, another, target] =
                ["open/clicked.md", "open/another.md", "target.md"].map(|name| root.join(name));
            for path in [&clicked, &another, &target] {
                std::fs::write(path, "# Text").unwrap();
            }
            let (handle, view) = open_app(cx, root.join("open"), Session::default());
            let (app, stage) = cx.read_entity(&view, |view, _| {
                (view.state().clone(), view.stage_entity().clone())
            });
            let open = |path: &Path, cx: &mut TestAppContext| {
                let node = node_at(cx, &view, path);
                app.update(cx, |state, cx| state.show(node, cx));
            };
            open(&clicked, cx);
            cx.run_until_parked();

            cx.update_window(handle, |_, window, cx| {
                stage.update(cx, |stage, cx| {
                    stage.follow_link(&clicked, "../target.md", window, cx);
                });
            })
            .unwrap();
            let mut on_stage = Some(&target);
            for (step, event) in order.iter().enumerate() {
                match event {
                    Meanwhile::TheFolderIsRefreshed => {
                        std::fs::write(root.join(format!("open/a{step}.md")), "").unwrap();
                        app.update(cx, AppState::refresh_and_land);
                    }
                    Meanwhile::AnotherDocumentIsOpened => {
                        open(&another, cx);
                        on_stage = Some(&another);
                    }
                    Meanwhile::TheDocumentIsOpenedAgain => {
                        open(&clicked, cx);
                        if on_stage != Some(&target) {
                            on_stage = Some(&clicked);
                        }
                    }
                    Meanwhile::SearchIsOpened => {
                        app.update(cx, AppState::open_search);
                        on_stage = None;
                    }
                }
            }
            cx.run_until_parked();
            let searching = app.read_with(cx, |state, _| state.shows_search());
            let asked = stage.update(cx, |stage, cx| stage.asked_file_path(cx));
            let asked = asked.as_ref().filter(|_| !searching);
            assert_eq!(asked, on_stage, "{order:?}");
        }
    }

    #[test]
    fn heading_matches_mixed_case_fragments() {
        let doc = "# Overview\n\n## Getting Started\n\nBody text.\n";
        assert!(heading(doc, "Getting-Started").is_some());
        assert!(heading(doc, "OVERVIEW").is_some());
        assert!(heading(doc, "missing").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_leads_to_a_file_here_and_to_no_other_computer() {
        let source = Path::new("/notes/a.md");
        let to = |href| destination(source, href).map(|(path, _)| path);
        assert_eq!(to("b.md"), Some("/notes/b.md".into()));
        assert_eq!(to("../c%20d.md"), Some("/c d.md".into()));
        for href in ["//host/share/b.md", "file://host/b.md", "https://a.b/c.md"] {
            assert_eq!(to(href), None, "{href}");
        }
        let (_, section) = destination(source, "b.md#Two%20words").unwrap();
        assert_eq!(section.as_deref(), Some("Two words"));
    }

    #[cfg(windows)]
    #[test]
    fn a_link_in_a_file_on_a_share_stays_on_its_server() {
        let source = Path::new(r"\\nas\docs\a.md");
        let to = |href| destination(source, href).map(|(path, _)| path);
        assert_eq!(to("b.md"), Some(r"\\nas\docs\b.md".into()));
        for href in ["//other/share/b.md", "file://other/share/b.md"] {
            assert_eq!(to(href), None, "{href}");
        }
        let local = destination(Path::new(r"C:\docs\a.md"), "//other/share/b.md");
        assert_eq!(local, None);
        let cross_drive = destination(Path::new(r"C:\docs\a.md"), "file:///D:/other.md");
        assert_eq!(cross_drive, None);
        let same_drive = destination(Path::new(r"C:\docs\a.md"), "file:///c:/docs/b.md");
        assert!(
            same_drive.is_some_and(|(p, _)| {
                p.to_string_lossy().eq_ignore_ascii_case(r"C:\docs\b.md")
            })
        );
    }
}
