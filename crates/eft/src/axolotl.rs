//! The axolotl that looks at you from behind the cards of `eft` alone.

use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::Rect;
use tui::ratatui::style::{Color, Style};

/// Its pixels, two in each row of the screen: the gills `g` and the skin
/// `s`. It lies on its side, the top of its head at the left. The eyes are
/// holes, and what is under them is behind the card.
const FACE: [&str; 16] = [
    "g g ", " gg ", "    ", " sss", "ssss", "ss  ", "ssss", "ssss", //
    "ssss", "ss  ", "ssss", " sss", "    ", " gg ", "g g ", "    ",
];

/// Draw it at the left of `cards`, if there is room for it.
pub fn draw(cards: Rect, buffer: &mut Buffer) {
    let wide = FACE[0].len() as u16;
    if cards.x < buffer.area.x + wide {
        return;
    }
    for (row, y) in FACE.chunks(2).zip(cards.top()..cards.bottom()) {
        for (k, x) in (cards.x - wide..cards.x).enumerate() {
            let (symbol, look) = match (color(row[0], k), color(row[1], k)) {
                (None, None) => continue,
                (Some(up), None) => ("▀", Style::new().fg(up)),
                (None, Some(down)) => ("▄", Style::new().fg(down)),
                (Some(up), Some(down)) if up == down => ("█", Style::new().fg(up)),
                (Some(up), Some(down)) => ("▀", Style::new().fg(up).bg(down)),
            };
            buffer[(x, y)].set_symbol(symbol).set_style(look);
        }
    }
}

fn color(row: &str, k: usize) -> Option<Color> {
    match row.as_bytes().get(k)? {
        b'g' => Some(Color::Rgb(214, 84, 128)),
        b's' => Some(Color::Rgb(250, 178, 200)),
        _ => None,
    }
}
