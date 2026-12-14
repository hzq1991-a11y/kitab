// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reorder open readers in the title bar and in the sidebar.

use super::*;
use gpui::{Div, EntityId, Stateful};

struct DraggedTab(EntityId);
struct TabPreview(SharedString);

impl Render for TabPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let st = Style::get(cx);
        div()
            .max_w(px(240.0))
            .px(px(10.0))
            .py(px(5.0))
            .truncate()
            .rounded(st.px(|m| m.control_radius))
            .bg(st.c(|c| c.raised))
            .shadow(st.elev())
            .text_size(st.px(|m| m.ui_text))
            .text_color(st.c(|c| c.text))
            .cursor(gpui::CursorStyle::ClosedHand)
            .child(self.0.clone())
    }
}

pub(super) fn attach(
    tab: Stateful<Div>,
    id: EntityId,
    title: SharedString,
    st: &Style,
    cx: &Context<Workspace>,
) -> Stateful<Div> {
    let workspace = cx.weak_entity();
    let accent = st.c(|c| c.accent);
    let placement = st.tabs;
    tab.on_drag(DraggedTab(id), move |_, _, _, cx| {
        cx.new(|_| TabPreview(title.clone()))
    })
    .drag_over::<DraggedTab>(move |s, drag, _, cx| {
        let Ok(Some((from, to))) = workspace.read_with(cx, |ws, _| ws.tab_move(drag.0, id)) else {
            return s;
        };
        // Moving forward inserts after the target, moving back before it.
        match (placement, from < to) {
            (TabsAt::Top, true) => s.border_r_2(),
            (TabsAt::Top, false) => s.border_l_2(),
            (TabsAt::Sidebar, true) => s.border_b_2(),
            (TabsAt::Sidebar, false) => s.border_t_2(),
        }
        .border_color(accent)
    })
    .on_drop(cx.listener(move |ws, drag: &DraggedTab, _, cx| ws.reorder_tab(drag.0, id, cx)))
}

impl Workspace {
    fn tab_move(&self, source: EntityId, target: EntityId) -> Option<(usize, usize)> {
        positions(
            self.tabs.iter().map(Entity::entity_id),
            self.pinned_n,
            source,
            target,
        )
    }

    pub(super) fn reorder_tab(
        &mut self,
        source: EntityId,
        target: EntityId,
        cx: &mut Context<Self>,
    ) {
        let Some((from, to)) = self.tab_move(source, target) else {
            return;
        };
        self.move_tab(from, to);
        self.reveal_tab = true;
        self.save_session(cx);
        cx.notify();
    }
}

// Resolve both ends at drop time. Session restore can insert readers during
// the drag, and either end may have closed. Only Pin/Unpin changes groups.
fn positions(
    mut ids: impl Iterator<Item = EntityId> + Clone,
    pinned: usize,
    source: EntityId,
    target: EntityId,
) -> Option<(usize, usize)> {
    let from = ids.clone().position(|id| id == source)?;
    let to = ids.position(|id| id == target)?;
    (from != to && (from < pinned) == (to < pinned)).then_some((from, to))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_live_tabs_and_keeps_pinned_and_regular_groups_separate() {
        let [a, b, c, d, gone] = [1_u64, 2, 3, 4, 5].map(EntityId::from);
        let resolve = |from, to| positions([a, b, c, d].into_iter(), 2, from, to);
        assert_eq!(resolve(a, b), Some((0, 1)));
        assert_eq!(resolve(d, c), Some((3, 2)));
        assert_eq!(resolve(c, b), None);
        assert_eq!(resolve(b, c), None);
        assert_eq!(resolve(c, c), None);
        assert_eq!(resolve(gone, c), None);
        assert_eq!(resolve(c, gone), None);
        assert_eq!(
            positions([a, b, gone, c, d].into_iter(), 2, d, c),
            Some((4, 3))
        );
    }

    #[test]
    fn dragging_across_the_active_reader_keeps_it_selected_in_both_directions() {
        for from in 0..5 {
            for to in 0..5 {
                let mut tabs = vec![0, 1, 2, 3, 4];
                let dragged = tabs.remove(from);
                tabs.insert(to, dragged);
                for active in 0..5 {
                    assert_eq!(tabs[moved_index(active, from, to)], active);
                }
            }
        }
    }
}
