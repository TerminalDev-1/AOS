//! AOS Write, the document app: a toolbar (New, Open, Save and the save
//! state), a white page on a canvas with word wrap and scrolling that follows
//! the caret, "# " lines shown as headings, and a status bar with words,
//! characters and the caret's line and column. Documents are plain text in
//! DOCUMENT.TXT.

use super::*;

pub(crate) const NEW: u8 = 1;
pub(crate) const OPEN: u8 = 2;
pub(crate) const SAVE: u8 = 3;

const INK: [u8; 3] = [30, 36, 52];
const MUTED: [u8; 3] = [104, 114, 136];
const ACCENT: [u8; 3] = [0, 103, 192];
const CANVAS: [u8; 3] = [233, 237, 245];
const TOOLBAR_H: usize = 52;
const STATUS_H: usize = 34;

/// Position of one character (or the end of the text) on the page.
#[derive(Clone, Copy)]
struct Glyph { index: usize, x: usize, y: usize, scale: usize, row_h: usize }

fn row_height(scale: usize) -> usize { if scale == 2 { 38 } else { 24 } }

/// Lays the text out with word wrap within `max_w` pixels. Lines that start
/// with "# " are headings. `visit` sees every character, then one final
/// glyph at the end of the text (byte 0).
fn layout(text: &[u8], max_w: usize, mut visit: impl FnMut(Glyph, u8)) {
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let mut scale = 1;
    let mut line_start = true;
    while i < text.len() {
        if line_start {
            scale = if text[i..].starts_with(b"# ") { 2 } else { 1 };
            line_start = false;
        }
        let rh = row_height(scale);
        let byte = text[i];
        if byte == b'\r' { i += 1; continue; }
        if byte == b'\n' {
            visit(Glyph { index: i, x, y, scale, row_h: rh }, byte);
            x = 0;
            y += rh + if scale == 2 { 8 } else { 0 };
            line_start = true;
            i += 1;
            continue;
        }
        // Word wrap: move a word that would overflow to the next row.
        if byte != b' ' && (i == 0 || text[i - 1] == b' ' || text[i - 1] == b'\n') {
            let mut width = 0;
            let mut j = i;
            while j < text.len() && text[j] != b' ' && text[j] != b'\n' && text[j] != b'\r' {
                width += char_advance(text[j], scale);
                j += 1;
            }
            if x > 0 && x + width > max_w { x = 0; y += rh; }
        }
        let advance = char_advance(byte, scale);
        if x > 0 && x + advance > max_w { x = 0; y += rh; }
        visit(Glyph { index: i, x, y, scale, row_h: rh }, byte);
        x += advance;
        i += 1;
    }
    if line_start { scale = 1; }
    visit(Glyph { index: text.len(), x, y, scale, row_h: row_height(scale) }, 0);
}

fn toolbar_buttons(info: &BootInfo) -> [(usize, usize, usize, usize, u8, &'static str); 3] {
    let (x, y, width, _) = window_rect(info);
    let top = y + 51 + (TOOLBAR_H - 32) / 2;
    let right = x + width - 20;
    [
        (right - 3 * 84 - 16, top, 76, 32, NEW, "New"),
        (right - 2 * 84 - 8, top, 76, 32, OPEN, "Open"),
        (right - 84, top, 84, 32, SAVE, "Save"),
    ]
}

/// The toolbar command under a click, if any.
pub(crate) fn toolbar_hit(info: &BootInfo, px: usize, py: usize) -> Option<u8> {
    toolbar_buttons(info).iter()
        .find(|(x, y, w, h, _, _)| px >= *x && px < x + w && py >= *y && py < y + h)
        .map(|button| button.4)
}

fn number(mut value: usize, out: &mut [u8]) -> usize {
    let mut digits = [0u8; 20];
    let mut len = 0;
    loop { digits[len] = b'0' + (value % 10) as u8; len += 1; value /= 10; if value == 0 { break; } }
    for i in 0..len { out[i] = digits[len - 1 - i]; }
    len
}

pub(crate) fn render(info: &BootInfo, text: &[u8], cursor: usize, modified: bool) {
    let (x, y, width, height) = window_rect(info);
    let body_y = y + 51;
    // Toolbar.
    fill_rect(info, x + 1, body_y, width - 2, TOOLBAR_H, [251, 252, 255]);
    fill_rect(info, x + 1, body_y + TOOLBAR_H - 1, width - 2, 1, [224, 229, 238]);
    let icon_x = x + 22;
    let icon_y = body_y + 13;
    rounded_rect(info, icon_x, icon_y, 20, 26, 3, [70, 110, 220], 255);
    for line in 0..3 { fill_rect(info, icon_x + 5, icon_y + 8 + line * 5, 10, 2, [255, 255, 255]); }
    draw_text(info, x + 54, body_y + 16, "Document", 1, INK);
    let chip = if modified { "Edited" } else { "Saved" };
    let chip_x = x + 54 + text_width("Document", 1) + 12;
    let chip_w = text_width(chip, 1) + 18;
    rounded_rect(info, chip_x, body_y + 14, chip_w, 24, 12,
                 if modified { [255, 240, 214] } else { [222, 242, 226] }, 255);
    draw_text(info, chip_x + 9, body_y + 17, chip, 1,
              if modified { [150, 90, 0] } else { [22, 112, 44] });
    for (bx, by, bw, bh, command, label) in toolbar_buttons(info) {
        if command == SAVE {
            rounded_rect(info, bx, by, bw, bh, 6, ACCENT, 255);
            draw_text(info, bx + (bw - text_width(label, 1)) / 2, by + 7, label, 1, [255, 255, 255]);
        } else {
            rounded_rect(info, bx, by, bw, bh, 6, [206, 212, 226], 255);
            rounded_rect(info, bx + 1, by + 1, bw - 2, bh - 2, 5, [255, 255, 255], 255);
            draw_text(info, bx + (bw - text_width(label, 1)) / 2, by + 7, label, 1, INK);
        }
    }

    // Canvas and page.
    let canvas_y = body_y + TOOLBAR_H;
    let canvas_h = height - 51 - TOOLBAR_H - STATUS_H - 1;
    fill_rect(info, x + 1, canvas_y, width - 2, canvas_h, CANVAS);
    let page_x = x + 44;
    let page_w = width - 88;
    let page_y = canvas_y + 16;
    let page_h = canvas_h - 16;
    rounded_rect(info, page_x - 2, page_y - 1, page_w + 4, page_h + 1, 4, [208, 214, 228], 255);
    rounded_rect(info, page_x - 1, page_y, page_w + 2, page_h, 3, [220, 225, 236], 255);
    fill_rect(info, page_x, page_y, page_w, page_h, [255, 255, 255]);
    let margin = 36;
    let text_x = page_x + margin;
    let text_top = page_y + 26;
    let max_w = page_w - 2 * margin;
    let visible_h = page_h - 26 - 12;

    // First pass: where the caret is, to scroll it into view.
    let mut caret = Glyph { index: 0, x: 0, y: 0, scale: 1, row_h: row_height(1) };
    layout(text, max_w, |glyph, _| if glyph.index == cursor { caret = glyph; });
    let scroll = (caret.y + caret.row_h).saturating_sub(visible_h);

    // Second pass: draw what's on the page.
    layout(text, max_w, |glyph, byte| {
        if glyph.y < scroll || glyph.y + glyph.row_h - scroll > visible_h { return; }
        let gy = text_top + glyph.y - scroll;
        if (32..=126).contains(&byte) {
            let heading_mark = glyph.scale == 2 && (byte == b'#' && (glyph.index == 0
                || text[glyph.index - 1] == b'\n'));
            let colour = if heading_mark { [176, 184, 204] } else if glyph.scale == 2 { [20, 40, 92] } else { INK };
            if let Ok(value) = core::str::from_utf8(&[byte]) {
                draw_text(info, text_x + glyph.x, gy + if glyph.scale == 2 { 2 } else { 2 }, value,
                          glyph.scale, colour);
            }
        }
    });
    if caret.y >= scroll {
        fill_rect(info, text_x + caret.x, text_top + caret.y - scroll, 2, caret.row_h - 2, ACCENT);
    }
    if scroll > 0 {
        // Fade the top edge to show there is more above.
        for row in 0..14 {
            blend_hline(info, page_x, page_y + row, page_w, [255, 255, 255], (255 - row * 18) as u8);
        }
    }

    // Status bar: words, characters, line and column.
    let status_y = y + height - STATUS_H - 1;
    fill_rect(info, x + 1, status_y, width - 2, 1, [224, 229, 238]);
    fill_rect(info, x + 16, status_y + 1, width - 32, STATUS_H - 8, [248, 250, 254]);
    let words = text.split(|b| b.is_ascii_whitespace()).filter(|w| !w.is_empty() && *w != b"#").count();
    let line = text[..cursor].iter().filter(|&&b| b == b'\n').count() + 1;
    let column = cursor - text[..cursor].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1) + 1;
    let mut status = [0u8; 96];
    let mut n = 0;
    for (label, value) in [(&b""[..], words), (&b" words    "[..], text.len()),
                           (&b" characters    Line "[..], line), (&b", column "[..], column)] {
        status[n..n + label.len()].copy_from_slice(label);
        n += label.len();
        n += number(value, &mut status[n..]);
    }
    draw_text(info, x + 24, status_y + 8, core::str::from_utf8(&status[..n]).unwrap_or(""), 1, MUTED);
    let hint = "Ctrl+S save   # heading";
    draw_text(info, x + width - 24 - text_width(hint, 1), status_y + 8, hint, 1, MUTED);
    mark_dirty(x, y, width, height);
}
