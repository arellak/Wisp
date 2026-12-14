use std::collections::VecDeque;

use super::Notice;

const WAITING_AT_MOST: usize = 4;

/// Windows replaces a shown balloon with the next one from the same icon, so notices that arrive
/// together go out one after another (GH-293).
#[derive(Debug, Default)]
pub(crate) struct NoticeQueue {
    busy: bool,
    waiting: VecDeque<Notice>,
}

impl NoticeQueue {
    /// Returns the notice to submit now, or keeps it until the current one ends.
    pub(crate) fn offer(&mut self, notice: Notice) -> Option<Notice> {
        if !self.busy {
            self.busy = true;
            return Some(notice);
        }
        let duplicate = self.waiting.iter().any(|w| w.title == notice.title);
        if !duplicate && self.waiting.len() < WAITING_AT_MOST {
            self.waiting.push_back(notice);
        }
        None
    }

    /// The shown notice ended, was clicked or never appeared. Returns the next one to submit.
    pub(crate) fn finished(&mut self) -> Option<Notice> {
        let next = self.waiting.pop_front();
        self.busy = next.is_some();
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::NoticeLevel;

    fn notice(title: &str) -> Notice {
        Notice {
            level: NoticeLevel::Warning,
            title: title.to_owned(),
            body: String::new(),
        }
    }

    #[test]
    fn a_second_notice_waits_until_the_first_has_ended() {
        let mut queue = NoticeQueue::default();
        assert_eq!(
            queue.offer(notice("Docker Desktop is also running")),
            Some(notice("Docker Desktop is also running")),
        );
        assert_eq!(queue.offer(notice("Docker context changed")), None);
        assert_eq!(queue.finished(), Some(notice("Docker context changed")));
        assert_eq!(queue.finished(), None);
        assert_eq!(
            queue.offer(notice("Wisp engine stopped")),
            Some(notice("Wisp engine stopped")),
            "an idle queue submits at once",
        );
    }

    #[test]
    fn repeated_and_surplus_notices_are_dropped() {
        let mut queue = NoticeQueue::default();
        queue.offer(notice("shown"));
        for title in ["a", "a", "b", "c", "d", "e"] {
            assert_eq!(queue.offer(notice(title)), None);
        }
        let rest: Vec<_> = std::iter::from_fn(|| queue.finished())
            .map(|n| n.title)
            .collect();
        assert_eq!(rest, ["a", "b", "c", "d"]);
    }
}
