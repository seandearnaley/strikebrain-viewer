//! Virtual result rows use the folder gallery's thumbnail decoder, cache and layout.
use super::{ExplorerPanel, Phase};
use crate::stage::gallery::{
    grid::{GAP, Grid},
    read,
    thumbs::{Look, Thumbs},
};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, IntoElement, ObjectFit, ParentElement as _, Styled as _, StyledImage as _,
    Window, container_query, div, img, prelude::*, px, uniform_list,
};
use std::{collections::HashSet, ops::Range, path::Path, sync::Arc};

pub(super) struct Previews {
    cache: Thumbs,
    loading: HashSet<Arc<Path>>,
}

impl Previews {
    pub(super) fn new(cx: &mut Context<ExplorerPanel>) -> Self {
        cx.on_release(|panel, cx| {
            for image in panel.content.previews.cache.drain() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            cache: Thumbs::with_budget(32 * 1024 * 1024),
            loading: HashSet::new(),
        }
    }
}

impl ExplorerPanel {
    pub(super) fn ranked_files(&self, cx: &Context<Self>) -> AnyElement {
        let gallery = self.content.gallery;
        let count = self.content.visible.len();
        let scroll = self.content.result_scroll.clone();
        let rows = cx.processor(|this, (range, grid): (Range<usize>, Grid), window, cx| {
            this.result_rows(range, grid, window, cx)
        });
        container_query(move |size, window, _| {
            let grid = if gallery {
                Grid::with_minimum(size, count, window.scale_factor(), px(112.))
            } else {
                Grid::list(size, count, px(40.))
            };
            uniform_list("ranked-files", grid.rows, move |range, window, cx| {
                rows((range, grid), window, cx)
            })
            .track_scroll(&scroll)
            .size_full()
        })
        .flex_1()
        .min_h_0()
        .into_any_element()
    }

    fn result_rows(
        &mut self,
        rows: Range<usize>,
        grid: Grid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Phase::Matches(results) = &self.content.phase else {
            return Vec::new();
        };
        let disabled = results.unavailable.is_some() || self.offline_reader();
        self.content.columns = grid.columns;
        rows.map(|row| {
            if !self.content.gallery {
                return self
                    .result_row(&self.content.visible[row], row, disabled, cx)
                    .into_any_element();
            }
            let first = row * grid.columns;
            let end = (first + grid.columns).min(self.content.visible.len());
            let tiles = (first..end)
                .map(|i| {
                    let hit = &self.content.visible[i];
                    let path: Arc<Path> = hit.path.as_path().into();
                    let name = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned();
                    let relative = path
                        .strip_prefix(self.content.folder.as_deref().unwrap_or(&path))
                        .unwrap_or(&path);
                    let directory = relative
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map_or_else(
                            || explorer::format_size(hit.size),
                            |p| p.display().to_string(),
                        );
                    let look = self.preview(&path, grid, disabled, window, cx);
                    let frame = div()
                        .w_full()
                        .h(grid.tile.height)
                        .overflow_hidden()
                        .rounded_md()
                        .bg(cx.theme().muted);
                    let frame = match look {
                        Some(Look::Picture(image)) => {
                            frame.child(img(image).size_full().object_fit(ObjectFit::Contain))
                        }
                        Some(Look::Text(head)) => frame.p_1().text_xs().child(head),
                        Some(Look::Icon) => frame.flex().items_center().justify_center().child(
                            gpui_kit::component::Icon::new(crate::row::file_icon(
                                path.extension()
                                    .and_then(|e| e.to_str())
                                    .unwrap_or_default(),
                            )),
                        ),
                        None => frame,
                    };
                    let menu_path = path.to_path_buf();
                    ListItem::new(("search-hit", i))
                        .w(grid.tile.width)
                        .selected(self.content.selected.as_deref() == Some(&path))
                        .disabled(disabled)
                        .accessibility_label(relative.to_string_lossy().into_owned())
                        .child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .child(frame)
                                .child(div().truncate().text_sm().child(name))
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(directory),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            w.focus(&this.focus_handle, cx);
                            this.open_hit(&path, cx);
                        }))
                        .context_menu(move |menu, _, _| {
                            crate::context_menu::build_path_menu(menu, menu_path.clone())
                        })
                })
                .collect::<Vec<_>>();
            h_flex()
                .w_full()
                .px(GAP)
                .pt(GAP)
                .gap(GAP)
                .h(grid.row_height + px(20.))
                .children(tiles)
                .into_any_element()
        })
        .collect()
    }

    fn preview(
        &mut self,
        path: &Arc<Path>,
        grid: Grid,
        disabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Look> {
        let generation = self.state.read(cx).staged().0;
        let fit = grid.thumbnail_box();
        let previews = &mut self.content.previews;
        if !disabled
            && previews.loading.len() < 2
            && let Some(reading) = previews.cache.wants(path, generation, fit)
            && previews.loading.insert(path.clone())
        {
            let key = path.clone();
            let path = path.clone();
            let svg = cx.svg_renderer();
            cx.spawn_in(window, async move |panel, cx| {
                let loaded = cx
                    .background_spawn(async move {
                        let name = path
                            .file_name()
                            .unwrap_or(path.as_os_str())
                            .to_string_lossy();
                        read::read(&path, &name, reading.held, fit, &svg, &false.into())
                    })
                    .await;
                let _alive = panel.update_in(cx, |panel, window, cx| {
                    let previews = &mut panel.content.previews;
                    previews.loading.remove(&key);
                    for image in previews.cache.insert(key, loaded, fit, generation) {
                        cx.drop_image(image, Some(window));
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        previews.cache.get(path)
    }
}
