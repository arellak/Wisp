use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
};

use slint::{Model, ModelNotify, ModelTracker};

use crate::{
    state::resources::{ContainerState, format},
    ui::{ActivityItem, StatusTone},
};

pub const CAPACITY: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub at: i64,
    pub text: String,
    pub tone: StatusTone,
}

/// The newest engine and container events first; their ages count from `now`.
#[derive(Default)]
pub struct ActivityModel {
    events: RefCell<VecDeque<Event>>,
    now: Cell<i64>,
    notify: ModelNotify,
}

impl ActivityModel {
    pub fn push(&self, at: i64, text: impl Into<String>, tone: StatusTone) {
        let mut events = self.events.borrow_mut();
        events.push_front(Event {
            at,
            text: text.into(),
            tone,
        });
        events.truncate(CAPACITY);
        drop(events);
        self.now.set(self.now.get().max(at));
        self.notify.reset();
    }

    pub fn refresh(&self, now: i64) {
        self.now.set(now);
        self.notify.reset();
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.borrow().iter().cloned().collect()
    }
}

impl Model for ActivityModel {
    type Data = ActivityItem;

    fn row_count(&self) -> usize {
        self.events.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<ActivityItem> {
        let events = self.events.borrow();
        let event = events.get(row)?;
        Some(ActivityItem {
            age: format::ago(event.at, self.now.get()).into(),
            text: event.text.as_str().into(),
            tone: event.tone,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// What a container state change reads like, or `None` for states not worth a line.
pub fn container_event(name: &str, state: ContainerState) -> Option<(String, StatusTone)> {
    let (verb, tone) = match state {
        ContainerState::Running => ("started", StatusTone::Success),
        ContainerState::Exited => ("stopped", StatusTone::Neutral),
        ContainerState::Paused => ("paused", StatusTone::Warning),
        ContainerState::Restarting => ("is restarting", StatusTone::Warning),
        ContainerState::Dead => ("died", StatusTone::Danger),
        ContainerState::Created | ContainerState::Removing | ContainerState::Unknown => {
            return None;
        }
    };
    Some((format!("{name} {verb}"), tone))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_events_first() {
        let model = ActivityModel::default();
        for i in 0..10 {
            model.push(1_000 + i, format!("event {i}"), StatusTone::Info);
        }
        assert_eq!(model.row_count(), CAPACITY);
        let first = model.row_data(0).unwrap();
        assert_eq!(first.text, "event 9");
        assert_eq!(first.age, "Less than a minute ago");
        model.refresh(1_009 + 120);
        assert_eq!(model.row_data(0).unwrap().age, "2 minutes ago");
        assert_eq!(model.events().last().unwrap().text, "event 2");
    }

    #[test]
    fn container_changes_read_as_sentences() {
        assert_eq!(
            container_event("web", ContainerState::Running),
            Some(("web started".to_owned(), StatusTone::Success)),
        );
        assert_eq!(
            container_event("web", ContainerState::Dead).unwrap().1,
            StatusTone::Danger,
        );
        assert_eq!(container_event("web", ContainerState::Created), None);
    }
}
