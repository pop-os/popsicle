// SPDX-License-Identifier: GPL-2.0-only

pub mod devices;
pub mod error;
pub mod flashing;
pub mod images;
pub mod summary;

pub fn size(bytes: u64) -> String {
    let exp = (1..=6).take_while(|&exp| bytes >= 1000u64.pow(exp)).count();
    if exp == 0 {
        return format!("{bytes} B");
    }
    format!(
        "{:.1} {}B",
        bytes as f64 / 1000u64.pow(exp as u32) as f64,
        char::from(b"kMGTPE"[exp - 1])
    )
}
