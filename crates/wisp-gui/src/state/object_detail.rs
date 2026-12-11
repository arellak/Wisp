use std::rc::Rc;

use slint::{ModelRc, VecModel};

use crate::{
    state::{resources::format, timestamp::Timestamp},
    ui::{self, KeyValue},
};

/// One tab of an `ObjectDetailDialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: String,
    pub items: Vec<(String, String)>,
    pub empty: &'static str,
}

impl Section {
    pub fn new(title: &str, items: Vec<(String, String)>, empty: &'static str) -> Self {
        Self {
            title: title.to_owned(),
            items,
            empty,
        }
    }

    /// The title with the number of items, for lists: "Labels (3)".
    pub fn counted(title: &str, items: Vec<(String, String)>, empty: &'static str) -> Self {
        Self::new(&format!("{title} ({})", items.len()), items, empty)
    }
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

pub fn loading(key: &str, title: &str, subtitle: &str) -> ui::ObjectDetail {
    ui::ObjectDetail {
        key: key.into(),
        title: title.into(),
        subtitle: subtitle.into(),
        loading: true,
        ..ui::ObjectDetail::default()
    }
}

pub fn ready(mut detail: ui::ObjectDetail, sections: Vec<Section>) -> ui::ObjectDetail {
    detail.loading = false;
    detail.error = "".into();
    detail.tabs = model(sections.iter().map(|s| s.title.as_str().into()).collect());
    detail.sections = model(
        sections
            .into_iter()
            .map(|section| ui::DetailSection {
                items: model(
                    section
                        .items
                        .into_iter()
                        .map(|(key, value)| KeyValue {
                            key: key.into(),
                            value: value.into(),
                        })
                        .collect(),
                ),
                empty: section.empty.into(),
            })
            .collect(),
    );
    detail
}

pub fn failed(mut detail: ui::ObjectDetail, message: &str) -> ui::ObjectDetail {
    detail.loading = false;
    detail.error = message.into();
    detail
}

/// "3 days ago" for an RFC 3339 time from the engine, or the text as it came.
pub fn when(created: &str) -> String {
    match Timestamp::parse(created) {
        Some(at) => format::ago(at.secs, format::unix_now()),
        None => created.to_owned(),
    }
}

pub fn yes_no(value: bool) -> String {
    if value { "Yes" } else { "No" }.to_owned()
}

pub fn pairs(items: &[(&str, String)]) -> Vec<(String, String)> {
    items
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}
