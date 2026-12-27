//! Selection of stored recaps to reuse, and their conversion to model input.

use std::{cmp::Reverse, collections::HashMap, sync::LazyLock};

use chrono::Duration;
use regex::{Captures, Regex};

use crate::{
    db::{models::TelegramChatHistory, recap_logs::ReusableRecap},
    services::rich_recap::{
        MAX_REFERENCES_PER_MARKER, RICH_RECAP_REFERENCE_PATTERN, RecapReuse, format_chat_id,
    },
};

#[cfg(test)]
mod golden;
#[cfg(test)]
mod tests;

/// How many messages an earlier recap may share with recaps already chosen.
/// Automatic recaps that run back to back can share a few at their edges.
const MAX_REUSED_RECAP_OVERLAP: usize = 5;

/// Whole milliseconds in Go's longest `time.Duration`, `i64::MAX` nanoseconds.
const MAX_GO_DURATION_MS: i64 = i64::MAX / 1_000_000;

// The application writes one link per source message, separated by single
// spaces, so consecutive links come from one source marker. Go's `\d` matches
// ASCII digits only, hence the explicit classes.
static STORED_REFERENCE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[[0-9]+\]\(https://t\.me/c/([0-9]+)/([0-9]+)\)")
        .expect("valid stored reference regex")
});
static STORED_REFERENCE_RUN_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\[[0-9]+\]\(https://t\.me/c/[0-9]+/[0-9]+\)(?: \[[0-9]+\]\(https://t\.me/c/[0-9]+/[0-9]+\))*",
    )
    .expect("valid stored reference run regex")
});

/// A stored recap chosen for a window, with the inclusive positions of the
/// first and last window rows it covers.
pub(super) struct Chosen<'a> {
    pub log: &'a ReusableRecap,
    pub start: usize,
    pub end: usize,
}

/// Recaps to merge, in window order, and the rows none of them covers.
pub(super) struct Selection<'a> {
    pub chosen: Vec<Chosen<'a>>,
    pub uncovered: Vec<&'a TelegramChatHistory>,
    pub reuse: RecapReuse,
}

/// Pick earlier recaps for the window, starting from the one that ends last.
///
/// A recap is skipped when its range contains a `dropped` message, since it may
/// carry text deleted on Telegram, when it shares more than
/// [`MAX_REUSED_RECAP_OVERLAP`] rows with recaps already picked, or when it
/// covers nothing new. `dropped` may be in any order. Returns `None` when
/// nothing is reusable or `histories` is not in message order.
pub(super) fn choose<'a>(
    histories: &'a [TelegramChatHistory],
    candidates: &'a [ReusableRecap],
    dropped: &[i64],
    now_ms: i64,
) -> Option<Selection<'a>> {
    // Positions are found by binary search over message IDs.
    if !histories.is_sorted_by_key(|history| history.message_id) {
        return None;
    }

    let mut eligible: Vec<_> = candidates
        .iter()
        .filter(|recap| {
            let range = recap.first_message_id..=recap.last_message_id;
            recap.first_message_id > 0
                && !range.is_empty()
                && !recap.recap_outputs.trim().is_empty()
                && !dropped.iter().any(|message_id| range.contains(message_id))
        })
        .collect();
    // Stable, so full ties keep the candidate order.
    eligible.sort_by_key(|recap| Reverse((recap.last_message_id, recap.created_at)));

    let mut covered = vec![false; histories.len()];
    let mut chosen = Vec::new();

    for log in eligible {
        // Both endpoints resolve to the leftmost row holding the message ID. A
        // missing last message ends the range at the row before its position.
        let start = histories.partition_point(|row| row.message_id < log.first_message_id);
        let mut end_exclusive =
            histories.partition_point(|row| row.message_id < log.last_message_id);
        if histories
            .get(end_exclusive)
            .is_some_and(|row| row.message_id == log.last_message_id)
        {
            end_exclusive += 1;
        }
        if start >= end_exclusive {
            continue;
        }

        let rows = &mut covered[start..end_exclusive];
        let overlap = rows.iter().filter(|is_covered| **is_covered).count();
        if overlap > MAX_REUSED_RECAP_OVERLAP || overlap == rows.len() {
            continue;
        }

        rows.fill(true);
        chosen.push(Chosen {
            log,
            start,
            end: end_exclusive - 1,
        });
    }

    let last_end = chosen.iter().map(|recap| recap.end).max()?;
    chosen.sort_by_key(|recap| recap.start);

    let uncovered: Vec<_> = histories
        .iter()
        .zip(&covered)
        .filter_map(|(row, is_covered)| (!is_covered).then_some(row))
        .collect();
    let age_ms = now_ms
        .saturating_sub(histories[last_end].chatted_at)
        .clamp(0, MAX_GO_DURATION_MS);
    let reuse = RecapReuse {
        reused_recaps: chosen.len(),
        summarized_messages: uncovered.len(),
        last_reused_message_age: Duration::milliseconds(age_ms),
    };

    Some(Selection {
        chosen,
        uncovered,
        reuse,
    })
}

/// Virtual message IDs shared by every part of a merge, so markers from
/// different parts never collide.
pub(super) struct MarkerSpace {
    pub virtual_to_real: HashMap<i64, i64>,
    /// IDs given to stored links. Appended histories are never looked up here.
    real_to_virtual: HashMap<i64, i64>,
    next_virtual_id: i64,
}

impl MarkerSpace {
    pub(super) fn new() -> Self {
        Self {
            virtual_to_real: HashMap::new(),
            real_to_virtual: HashMap::new(),
            next_virtual_id: 1,
        }
    }

    /// Turn a stored detailed recap back into model input.
    ///
    /// Links to messages of `chat_id` become source markers and links to other
    /// chats are dropped. The pipe escaping added by the detailed sanitizer is
    /// undone, so sanitizing the merged recap does not escape it twice.
    pub(super) fn stored(&mut self, recap: &str, chat_id: i64) -> String {
        let chat_path = format_chat_id(chat_id);

        let converted = STORED_REFERENCE_RUN_PATTERN.replace_all(recap, |run: &Captures<'_>| {
            let mut virtual_ids = Vec::with_capacity(MAX_REFERENCES_PER_MARKER);

            for reference in STORED_REFERENCE_PATTERN.captures_iter(&run[0]) {
                if virtual_ids.len() == MAX_REFERENCES_PER_MARKER {
                    break;
                }
                if reference[1] != chat_path {
                    continue;
                }
                // Overflowing IDs fail to parse and are dropped like zero.
                let Some(real_id) = reference[2].parse().ok().filter(|id: &i64| *id > 0) else {
                    continue;
                };

                let virtual_id = self.virtual_id(real_id);
                if !virtual_ids.contains(&virtual_id) {
                    virtual_ids.push(virtual_id);
                }
            }

            if virtual_ids.is_empty() {
                return String::new();
            }
            let virtual_ids: Vec<_> = virtual_ids.iter().map(i64::to_string).collect();
            format!("{{{{tg-ref:{}}}}}", virtual_ids.join(","))
        });

        converted.replace(r"\|", "|").trim().to_owned()
    }

    /// Format histories for the recap model with fresh virtual IDs.
    pub(super) fn append_histories(&mut self, histories: &[&TelegramChatHistory]) -> String {
        let (prompt, next_virtual_id) = super::append_rich_recap_prompt(
            histories.iter().copied(),
            &mut self.virtual_to_real,
            self.next_virtual_id,
        );
        self.next_virtual_id = next_virtual_id;

        prompt
    }

    fn virtual_id(&mut self, real_id: i64) -> i64 {
        if let Some(virtual_id) = self.real_to_virtual.get(&real_id) {
            return *virtual_id;
        }

        let virtual_id = self.next_virtual_id;
        self.next_virtual_id += 1;
        self.virtual_to_real.insert(virtual_id, real_id);
        self.real_to_virtual.insert(real_id, virtual_id);

        virtual_id
    }
}

/// Remove source markers and the spaces left at line ends.
pub(super) fn strip_markers(markdown: &str) -> String {
    RICH_RECAP_REFERENCE_PATTERN
        .replace_all(markdown, "")
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}
