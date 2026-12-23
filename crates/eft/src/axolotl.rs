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

/// What it does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pose {
    #[default]
    Looks,
    /// Its eyes are closed.
    Blinks,
    /// Its gills are folded back a little.
    Folds,
}

/// What it does one after the other, each for some milliseconds, and then
/// again from the first: a blink, a wiggle of the gills, two blinks.
const LIFE: [(Pose, u64); 12] = [
    (Pose::Looks, 4000),
    (Pose::Blinks, 150),
    (Pose::Looks, 3500),
    (Pose::Folds, 200),
    (Pose::Looks, 200),
    (Pose::Folds, 200),
    (Pose::Looks, 200),
    (Pose::Folds, 200),
    (Pose::Looks, 4000),
    (Pose::Blinks, 150),
    (Pose::Looks, 150),
    (Pose::Blinks, 150),
];

/// What it does `ms` milliseconds after it came, and for how many more.
pub fn pose(ms: u64) -> (Pose, u64) {
    let mut left = ms % LIFE.iter().map(|(_, long)| long).sum::<u64>();
    for (pose, long) in LIFE {
        if left < long {
            return (pose, long - left);
        }
        left -= long;
    }
    LIFE[0]
}

/// Draw it at the left of `cards`, if there is room for it.
pub fn draw(cards: Rect, pose: Pose, buffer: &mut Buffer) {
    let wide = FACE[0].len() as u16;
    if cards.x < buffer.area.x + wide {
        return;
    }
    for (row, y) in FACE.chunks(2).zip(cards.top()..cards.bottom()) {
        for (k, x) in (cards.x - wide..cards.x).enumerate() {
            let (symbol, look) = match (color(row[0], k, pose), color(row[1], k, pose)) {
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

fn color(row: &str, k: usize, pose: Pose) -> Option<Color> {
    let gills = row.contains('g');
    let k = match pose {
        Pose::Folds if gills => k.checked_sub(1)?,
        _ => k,
    };
    match row.as_bytes().get(k)? {
        b'g' => Some(Color::Rgb(214, 84, 128)),
        b's' => Some(Color::Rgb(250, 178, 200)),
        // The lid of an eye: only the rows with one begin with skin and
        // have a hole.
        _ if pose == Pose::Blinks && row.starts_with('s') => Some(Color::Rgb(226, 136, 164)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_looks_most_of_the_time_and_each_pose_ends_where_the_next_begins() {
        let (mut ms, mut seen) = (0, Vec::new());
        for _ in LIFE {
            let (now, left) = pose(ms);
            assert_eq!(pose(ms + left - 1), (now, 1));
            seen.push((now, left));
            ms += left;
        }
        assert_eq!(seen, LIFE);
        // Then again from the first.
        assert_eq!(pose(ms), LIFE[0]);
        let looks = LIFE.iter().filter(|(pose, _)| *pose == Pose::Looks);
        assert!(looks.map(|(_, long)| long).sum::<u64>() * 10 > ms * 9);
    }
}
