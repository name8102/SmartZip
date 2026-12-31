use serde::Serialize;

pub const SCORER_VERSION: u16 = 2;

/// Character-frequency evidence, not a probability or a codec guarantee.
/// Only compares the short-field CJK candidates; contextual evidence can win.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Profile {
    pub encoding: &'static str,
    pub score: f32,
    pub margin: f32,
}

#[derive(Default)]
pub(crate) struct Ranking {
    best: Option<Profile>,
    second: f32,
}

impl Ranking {
    pub fn eligible(raw: &[u8], evidence: usize) -> bool {
        (2..=16).contains(&evidence) && raw.len() <= 256
    }
    pub fn observe(&mut self, encoding: &'static str, text: &str) {
        let shift = match encoding {
            "GB18030" => 0,
            "Big5" => 3,
            "EUC-JP" | "Shift_JIS" => 6,
            "EUC-KR" => 9,
            _ => return,
        };
        let mut sum = 0;
        let mut n = 0;
        let rows = include_bytes!("../model/profile.bin").as_chunks::<4>().0;
        for c in text.chars().filter(|c| !c.is_ascii()) {
            n += 1;
            if let Ok(index) =
                rows.binary_search_by_key(&(c as u32), |r| u16::from_le_bytes([r[0], r[1]]) as u32)
            {
                let row = rows[index];
                sum += (u16::from_le_bytes([row[2], row[3]]) >> shift) & 7;
            }
        }
        if n < 2 {
            return;
        }
        let score = sum as f32 / n as f32;
        let first = self.best.map_or(0., |v| v.score);
        if score > first {
            self.second = first;
            self.best = Some(Profile {
                encoding,
                score,
                margin: 0.,
            });
        } else {
            self.second = self.second.max(score);
        }
    }
    pub fn finish(self) -> Option<Profile> {
        self.best.map(|mut v| {
            v.margin = v.score - self.second;
            v
        })
    }
}
