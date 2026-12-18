//! Creator piece browser: every hairstyle, top, pair of shoes ... of one Creator row as a list
//! with a search box, the catalog's sub-categories and a random pick, instead of stepping
//! through hundreds of pieces with the arrows.
//!
//! A piece is chosen by its position, the same 1-based number the row's arrows step through
//! (0 = the row's "Default" or "None"), so saved looks and the wire format stay unchanged.

use crate::metaped_wardrobe::{
    AccessoryGroup, WardrobeGender, WardrobeItem, WardrobeSlot, count_for_group_and_gender,
    is_grouped_accessory, item_at_group_and_gender, items_for_slot_and_gender, never_shows_on,
};

use super::{
    COL_ACCENT_BLUE, COL_ACTION, COL_BG_APP, COL_BG_HOVER, COL_BG_ROW_ALT, COL_BG_SURFACE,
    COL_BORDER, COL_INK, COL_TEXT_MUTED, COL_TEXT_PRIMARY, CreatorAppearanceDraft, CreatorField,
    HitAction, HitRect, OverlayCanvas, OverlayCommand, OverlayFont, StandaloneOverlayUi,
};

/// One choice in the browser: the value the row takes and the catalog piece it stands for.
#[derive(Copy, Clone, Debug)]
pub struct Piece {
    pub pos: u16,
    pub item: &'static WardrobeItem,
}

/// True for the rows the browser can list.
pub const fn browsable(field: CreatorField) -> bool {
    matches!(
        field,
        CreatorField::HairStyle
            | CreatorField::HairColor
            | CreatorField::BeardStyle
            | CreatorField::EyebrowsStyle
            | CreatorField::TopStyle
            | CreatorField::PantsStyle
            | CreatorField::ShoesStyle
            | CreatorField::HatStyle
            | CreatorField::GlassesStyle
            | CreatorField::AccStyle
    )
}

/// The browser's title for a row.
pub const fn title(field: CreatorField) -> &'static str {
    match field {
        CreatorField::HairStyle => "Hairstyles",
        CreatorField::HairColor => "Hair colors",
        CreatorField::BeardStyle => "Facial hair",
        CreatorField::EyebrowsStyle => "Eyebrows",
        CreatorField::TopStyle => "Tops",
        CreatorField::PantsStyle => "Pants",
        CreatorField::ShoesStyle => "Shoes",
        CreatorField::HatStyle => "Hats",
        CreatorField::GlassesStyle => "Glasses",
        CreatorField::AccStyle => "Accessories",
        _ => "Pieces",
    }
}

/// What position 0 is called on the row.
pub const fn none_label(field: CreatorField) -> &'static str {
    match field {
        CreatorField::BeardStyle
        | CreatorField::HatStyle
        | CreatorField::GlassesStyle
        | CreatorField::AccStyle => "None",
        _ => "Default",
    }
}

fn slot_pieces(slot: WardrobeSlot, gender: WardrobeGender) -> Vec<Piece> {
    items_for_slot_and_gender(slot, gender)
        .into_iter()
        .enumerate()
        .filter(|(_, item)| !never_shows_on(item.hash, gender))
        .map(|(i, item)| Piece {
            pos: u16::try_from(i + 1).unwrap_or(u16::MAX),
            item,
        })
        .collect()
}

fn group_pieces(group: AccessoryGroup, gender: WardrobeGender) -> Vec<Piece> {
    (0..count_for_group_and_gender(group, gender))
        .filter_map(|i| {
            item_at_group_and_gender(group, gender, i).map(|item| Piece {
                pos: u16::try_from(i + 1).unwrap_or(u16::MAX),
                item,
            })
        })
        .collect()
}

/// Every piece the row offers a `gender` body, in the arrows' order.
pub fn pieces(field: CreatorField, gender: WardrobeGender) -> Vec<Piece> {
    match field {
        CreatorField::HairStyle => slot_pieces(WardrobeSlot::Hair, gender),
        CreatorField::HairColor => slot_pieces(WardrobeSlot::HairColor, gender),
        CreatorField::BeardStyle => slot_pieces(WardrobeSlot::FacialHair, gender),
        CreatorField::EyebrowsStyle => slot_pieces(WardrobeSlot::Eyebrows, gender),
        CreatorField::TopStyle => slot_pieces(WardrobeSlot::Top, gender),
        CreatorField::PantsStyle => slot_pieces(WardrobeSlot::Pants, gender),
        CreatorField::ShoesStyle => slot_pieces(WardrobeSlot::Shoes, gender),
        CreatorField::HatStyle => group_pieces(AccessoryGroup::Hat, gender),
        CreatorField::GlassesStyle => group_pieces(AccessoryGroup::Glasses, gender),
        CreatorField::AccStyle => slot_pieces(WardrobeSlot::Accessory, gender)
            .into_iter()
            .filter(|p| !is_grouped_accessory(p.item))
            .collect(),
        _ => Vec::new(),
    }
}

/// The sub-categories among `pieces`, in the order they first appear.
pub fn sub_categories(pieces: &[Piece]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for p in pieces {
        if !out.contains(&p.item.sub_category) {
            out.push(p.item.sub_category);
        }
    }
    out
}

/// The pieces in sub-category `sub` (all when `None`) whose name holds every word of `query`.
pub fn filter(pieces: &[Piece], sub: Option<&str>, query: &str) -> Vec<Piece> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    pieces
        .iter()
        .filter(|p| sub.is_none_or(|s| p.item.sub_category == s))
        .filter(|p| {
            if words.is_empty() {
                return true;
            }
            let name = p.item.display_name.to_lowercase();
            words.iter().all(|w| name.contains(w.as_str()))
        })
        .copied()
        .collect()
}

/// The row's current position.
pub fn current_pos(field: CreatorField, app: &CreatorAppearanceDraft) -> u16 {
    match field {
        CreatorField::HairStyle => app.hair_style,
        CreatorField::HairColor => u16::from(app.hair_color),
        CreatorField::BeardStyle => app.beard_style,
        CreatorField::EyebrowsStyle => u16::from(app.top_texture),
        CreatorField::TopStyle => app.top_drawable,
        CreatorField::PantsStyle => app.pants_drawable,
        CreatorField::ShoesStyle => app.shoes_drawable,
        CreatorField::HatStyle => app.hat,
        CreatorField::GlassesStyle => app.glasses,
        CreatorField::AccStyle => app.accessories_drawable,
        _ => 0,
    }
}

/// Sets the row to `pos`. The caller re-resolves the item hashes afterwards.
pub fn set_pos(field: CreatorField, app: &mut CreatorAppearanceDraft, pos: u16) {
    let small = u8::try_from(pos).unwrap_or(u8::MAX);
    match field {
        CreatorField::HairStyle => app.hair_style = pos,
        CreatorField::HairColor => app.hair_color = small,
        CreatorField::BeardStyle => app.beard_style = pos,
        CreatorField::EyebrowsStyle => app.top_texture = small,
        CreatorField::TopStyle => app.top_drawable = pos,
        CreatorField::PantsStyle => app.pants_drawable = pos,
        CreatorField::ShoesStyle => app.shoes_drawable = pos,
        CreatorField::HatStyle => app.hat = pos,
        CreatorField::GlassesStyle => app.glasses = pos,
        CreatorField::AccStyle => app.accessories_drawable = pos,
        _ => {}
    }
}

/// `1078` as "1,078".
pub fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl StandaloneOverlayUi {
    /// Opens the browser panel on the pieces of `field`, scrolled to the one worn now.
    pub(super) fn open_creator_pieces(&mut self, field: CreatorField) {
        self.creator_pieces = Some(field);
        self.creator_pieces_sub = None;
        self.creator_browse_query.clear();
        self.creator_browse_scroll = 0;
        self.creator_browse_open = true;
        self.creator_browse_focused = true;
        let cur = current_pos(field, &self.creator_appearance);
        self.scroll_pieces_to(cur);
    }

    /// Every piece of the open row for the current body (before search and sub-category).
    pub(super) fn creator_piece_all(&self) -> Vec<Piece> {
        let gender = crate::metaped_wardrobe::model_gender(self.creator_appearance.ped_model);
        self.creator_pieces
            .map(|f| pieces(f, gender))
            .unwrap_or_default()
    }

    /// The open row's sub-categories.
    pub(super) fn creator_piece_subs(&self) -> Vec<&'static str> {
        sub_categories(&self.creator_piece_all())
    }

    /// What the piece browser lists: the open row's pieces after sub-category and search.
    pub(super) fn creator_piece_list(&self) -> Vec<Piece> {
        filter(
            &self.creator_piece_all(),
            self.creator_pieces_sub,
            &self.creator_browse_query,
        )
    }

    /// Scrolls the piece list so position `pos` shows (row 0 is "None" / "Default").
    pub(super) fn scroll_pieces_to(&mut self, pos: u16) {
        if let Some(i) = self.creator_piece_list().iter().position(|p| p.pos == pos) {
            let visible = self.creator_browse_visible.max(1);
            let row = i + 1;
            if row < self.creator_browse_scroll || row >= self.creator_browse_scroll + visible {
                self.creator_browse_scroll = row.saturating_sub(visible / 2);
            }
        }
    }

    /// Wears position `pos` of the open row and previews it.
    pub(super) fn wear_creator_piece(&mut self, pos: u16) -> Option<OverlayCommand> {
        let field = self.creator_pieces?;
        set_pos(field, &mut self.creator_appearance, pos);
        self.sync_creator_wardrobe_hashes();
        Some(OverlayCommand::PreviewCharacterAppearance(
            self.creator_appearance,
        ))
    }

    /// The piece browser: every piece of one Creator row with search, sub-category tabs and a
    /// random pick. Shares the character browser's panel, search text and scroll.
    pub(super) fn draw_creator_pieces(
        &mut self,
        canvas: &mut OverlayCanvas,
        bx: i32,
        by: i32,
        w: i32,
        bh: i32,
    ) {
        let Some(field) = self.creator_pieces else {
            return;
        };
        let bw = 400.min(w - bx - 16);
        if bw < 240 {
            return;
        }
        let font = OverlayFont::Outfit;
        let all = self.creator_piece_all();
        let subs = sub_categories(&all);
        let list = self.creator_piece_list();
        canvas.fill_rect(bx, by, bw, bh, COL_BG_APP);
        canvas.fill_rect(bx, by, bw, 44, COL_BG_SURFACE);
        canvas.stroke_rect(bx, by, bw, bh, 1, COL_BORDER);
        canvas.fill_rect(bx, by + 44, bw, 1, COL_BORDER);
        let title = title(field);
        canvas.draw_text_styled(bx + 16, by + 12, title, font, 18, 700, COL_TEXT_PRIMARY);
        let (tw, _) = OverlayCanvas::measure_text(title, font, 18, 700);
        canvas.draw_text_styled(
            bx + 16 + tw + 8,
            by + 16,
            &group_thousands(all.len()),
            font,
            13,
            600,
            COL_TEXT_MUTED,
        );
        let close_btn = HitRect::new(bx + bw - 84, by + 8, 68, 28);
        self.action_button(
            canvas,
            close_btn,
            "Close",
            false,
            HitAction::CreatorPieces(field),
        );
        let mut cy = by + 56;

        // Search box.
        let search = HitRect::new(bx + 16, cy, bw - 32, 32);
        canvas.fill_rect(search.x, search.y, search.w, search.h, COL_BG_ROW_ALT);
        canvas.stroke_rect(
            search.x,
            search.y,
            search.w,
            search.h,
            1,
            if self.creator_browse_focused {
                COL_ACCENT_BLUE
            } else {
                COL_BORDER
            },
        );
        let (text, col) = if self.creator_browse_query.is_empty() && !self.creator_browse_focused {
            (format!("Search {}", title.to_lowercase()), COL_TEXT_MUTED)
        } else if self.creator_browse_focused {
            (format!("{}_", self.creator_browse_query), COL_TEXT_PRIMARY)
        } else {
            (self.creator_browse_query.clone(), COL_TEXT_PRIMARY)
        };
        canvas.draw_text_clipped(
            search.x + 10,
            search.y + 7,
            search.w - 20,
            &text,
            font,
            14,
            600,
            col,
        );
        self.hit_rects
            .push((search, HitAction::CreatorBrowseFocusSearch));
        cy += 42;

        // Sub-category tabs when there is more than one, wrapped over as many lines as needed.
        if subs.len() > 1 {
            let mut tabs: Vec<(Option<u8>, &str)> = vec![(None, "All")];
            for (i, sub) in subs.iter().enumerate() {
                if let Ok(i) = u8::try_from(i) {
                    tabs.push((Some(i), sub));
                }
            }
            let mut tx = bx + 16;
            for (idx, label) in tabs {
                let (lw, lh) = OverlayCanvas::measure_text(label, font, 13, 600);
                let tab_w = lw + 20;
                if tx + tab_w > bx + bw - 16 {
                    tx = bx + 16;
                    cy += 32;
                }
                let rect = HitRect::new(tx, cy, tab_w, 26);
                let selected = match idx {
                    None => self.creator_pieces_sub.is_none(),
                    Some(i) => self.creator_pieces_sub == subs.get(usize::from(i)).copied(),
                };
                let bg = if selected {
                    COL_ACTION
                } else if rect.contains(self.cursor_x, self.cursor_y) {
                    COL_BG_HOVER
                } else {
                    COL_BG_SURFACE
                };
                canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
                canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, COL_BORDER);
                canvas.draw_text_styled(
                    rect.x + 10,
                    rect.y + (rect.h - lh) / 2,
                    label,
                    font,
                    13,
                    600,
                    if selected { COL_INK } else { COL_TEXT_PRIMARY },
                );
                self.hit_rects
                    .push((rect, HitAction::CreatorPiecesSub(idx)));
                tx += tab_w + 6;
            }
            cy += 36;
        }

        // Count and the random pick.
        let count_line = if list.len() == all.len() {
            format!("{} to choose from", group_thousands(all.len()))
        } else {
            format!(
                "{} of {} match",
                group_thousands(list.len()),
                group_thousands(all.len())
            )
        };
        canvas.draw_text_styled(bx + 16, cy + 6, &count_line, font, 12, 600, COL_TEXT_MUTED);
        let random_btn = HitRect::new(bx + bw - 16 - 84, cy, 84, 26);
        self.ghost_button(canvas, random_btn, "Random", HitAction::CreatorPiecesRandom);
        cy += 36;

        // The list: "None" / "Default" first when nothing narrows it, then the pieces.
        let narrowed =
            self.creator_pieces_sub.is_some() || !self.creator_browse_query.trim().is_empty();
        let mut rows: Vec<(u16, &str, &str)> = Vec::with_capacity(list.len() + 1);
        if !narrowed {
            rows.push((0, none_label(field), ""));
        }
        let show_sub = self.creator_pieces_sub.is_none() && subs.len() > 1;
        for p in &list {
            rows.push((
                p.pos,
                p.item.display_name,
                if show_sub { p.item.sub_category } else { "" },
            ));
        }
        let row_h = 30;
        let list_bottom = by + bh - 12;
        let visible = usize::try_from(((list_bottom - cy) / row_h).max(1)).unwrap_or(1);
        self.creator_browse_visible = visible;
        let max_scroll = rows.len().saturating_sub(visible);
        if self.creator_browse_scroll > max_scroll {
            self.creator_browse_scroll = max_scroll;
        }
        let first = self.creator_browse_scroll;
        let current = current_pos(field, &self.creator_appearance);
        let rows_w = bw - 32 - 8;
        for (i, (pos, name, right)) in rows.iter().enumerate().skip(first).take(visible) {
            let ry = cy + (i - first) as i32 * row_h;
            let rect = HitRect::new(bx + 16, ry, rows_w, row_h - 2);
            let selected = *pos == current;
            let bg = if rect.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else if selected {
                COL_BG_ROW_ALT
            } else {
                COL_BG_SURFACE
            };
            canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
            if selected {
                canvas.fill_rect(rect.x, rect.y, 3, rect.h, COL_ACTION);
            }
            let (rw, _) = OverlayCanvas::measure_text(right, font, 12, 600);
            canvas.draw_text_clipped(
                rect.x + 12,
                rect.y + 6,
                rect.w - 24 - rw - 8,
                name,
                font,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
            if !right.is_empty() {
                canvas.draw_text_styled(
                    rect.x + rect.w - 12 - rw,
                    rect.y + 7,
                    right,
                    font,
                    12,
                    600,
                    COL_TEXT_MUTED,
                );
            }
            self.hit_rects
                .push((rect, HitAction::CreatorPiecesPick(*pos)));
        }
        if rows.len() > visible {
            let track_x = bx + bw - 16 - 4;
            let track_h = visible as i32 * row_h - 2;
            canvas.fill_rect(track_x, cy, 4, track_h, COL_BG_SURFACE);
            let thumb_h = ((track_h as usize * visible) / rows.len()).max(24) as i32;
            let thumb_y = cy + ((track_h - thumb_h) as usize * first / max_scroll.max(1)) as i32;
            canvas.fill_rect(track_x, thumb_y, 4, thumb_h, COL_TEXT_MUTED);
        }
        if rows.is_empty() {
            canvas.draw_text_styled(
                bx + 16,
                cy + 8,
                "Nothing matches that search",
                font,
                14,
                600,
                COL_TEXT_MUTED,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn thousands_get_commas() {
        assert_eq!(super::group_thousands(7), "7");
        assert_eq!(super::group_thousands(1078), "1,078");
        assert_eq!(super::group_thousands(1234567), "1,234,567");
    }

    use super::*;

    const FIELDS: [CreatorField; 10] = [
        CreatorField::HairStyle,
        CreatorField::HairColor,
        CreatorField::BeardStyle,
        CreatorField::EyebrowsStyle,
        CreatorField::TopStyle,
        CreatorField::PantsStyle,
        CreatorField::ShoesStyle,
        CreatorField::HatStyle,
        CreatorField::GlassesStyle,
        CreatorField::AccStyle,
    ];

    #[test]
    fn every_row_lists_pieces_for_both_bodies() {
        for gender in [WardrobeGender::Male, WardrobeGender::Female] {
            for field in FIELDS {
                if field == CreatorField::BeardStyle && gender == WardrobeGender::Female {
                    continue;
                }
                let list = pieces(field, gender);
                assert!(!list.is_empty(), "{field:?} {gender:?}");
                assert!(
                    list.windows(2).all(|w| w[0].pos < w[1].pos),
                    "{field:?} in order"
                );
            }
        }
        assert!(pieces(CreatorField::TopStyle, WardrobeGender::Male).len() > 500);
    }

    #[test]
    fn a_picked_position_wears_the_listed_piece() {
        use crate::metaped_wardrobe::{item_at_slot_and_gender, model_gender};
        let mut app = CreatorAppearanceDraft::default();
        let gender = model_gender(app.ped_model);
        let list = pieces(CreatorField::TopStyle, gender);
        let pick = list[list.len() / 2];
        set_pos(CreatorField::TopStyle, &mut app, pick.pos);
        assert_eq!(current_pos(CreatorField::TopStyle, &app), pick.pos);
        let worn = item_at_slot_and_gender(WardrobeSlot::Top, gender, usize::from(pick.pos) - 1);
        assert_eq!(worn.map(|i| i.hash), Some(pick.item.hash));

        let hats = pieces(CreatorField::HatStyle, gender);
        let hat = hats[hats.len() - 1];
        assert_eq!(
            item_at_group_and_gender(AccessoryGroup::Hat, gender, usize::from(hat.pos) - 1)
                .map(|i| i.hash),
            Some(hat.item.hash)
        );
        assert!(
            pieces(CreatorField::AccStyle, gender)
                .iter()
                .all(|p| !is_grouped_accessory(p.item)),
            "hats and glasses have their own rows"
        );
    }

    #[test]
    fn search_and_sub_categories_narrow_the_list() {
        let list = pieces(CreatorField::TopStyle, WardrobeGender::Male);
        let subs = sub_categories(&list);
        assert!(subs.contains(&"Jackets & Coats"), "{subs:?}");
        let jackets = filter(&list, Some("Jackets & Coats"), "");
        assert!(!jackets.is_empty() && jackets.len() < list.len());
        assert!(
            jackets
                .iter()
                .all(|p| p.item.sub_category == "Jackets & Coats")
        );
        let tanks = filter(&list, None, "TANK white");
        assert!(!tanks.is_empty());
        assert!(tanks.iter().all(|p| {
            let n = p.item.display_name.to_lowercase();
            n.contains("tank") && n.contains("white")
        }));
        assert!(filter(&list, None, "zzzz-nothing").is_empty());
    }
}
