use std::collections::BTreeMap;

use crate::{
    state::resources::{ResourceView, format},
    ui::{CountTile, Page},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub containers: usize,
    pub running: usize,
    pub images: usize,
    pub image_bytes: i64,
    pub volumes: usize,
    pub projects: usize,
    pub running_projects: usize,
}

impl Counts {
    pub fn of(view: &ResourceView<'_>) -> Self {
        let images: BTreeMap<String, i64> = view
            .images
            .items()
            .into_iter()
            .map(|image| (image.id, image.size))
            .collect();
        Self {
            containers: view.containers.len(),
            running: view.containers.count_where(|c| c.state.is_running()),
            images: images.len(),
            image_bytes: images.values().sum(),
            volumes: view.volumes.len(),
            projects: view.projects.len(),
            running_projects: view.projects.count_where(|p| p.running > 0),
        }
    }

    pub fn tiles(&self) -> Vec<CountTile> {
        let tile = |label: &str, value: usize, detail: String, page| CountTile {
            label: label.into(),
            value: value.to_string().into(),
            detail: detail.into(),
            page,
        };
        vec![
            tile(
                "Containers",
                self.containers,
                format!("{} running", self.running),
                Page::Containers,
            ),
            tile(
                "Compose projects",
                self.projects,
                format!("{} running", self.running_projects),
                Page::Compose,
            ),
            tile(
                "Images",
                self.images,
                if self.images == 0 {
                    String::new()
                } else {
                    format::size(self.image_bytes)
                },
                Page::Images,
            ),
            tile("Volumes", self.volumes, String::new(), Page::Volumes),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_images_have_no_size() {
        assert_eq!(Counts::default().tiles()[2].detail, "");
    }

    #[test]
    fn tiles_lead_to_their_pages() {
        let counts = Counts {
            containers: 5,
            running: 2,
            images: 3,
            image_bytes: 1_500_000_000,
            volumes: 4,
            projects: 1,
            running_projects: 1,
        };
        let tiles = counts.tiles();
        let summary: Vec<(String, String, String, Page)> = tiles
            .iter()
            .map(|t| {
                (
                    t.label.to_string(),
                    t.value.to_string(),
                    t.detail.to_string(),
                    t.page,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "Containers".into(),
                    "5".into(),
                    "2 running".into(),
                    Page::Containers
                ),
                (
                    "Compose projects".into(),
                    "1".into(),
                    "1 running".into(),
                    Page::Compose
                ),
                ("Images".into(), "3".into(), "1.50GB".into(), Page::Images),
                ("Volumes".into(), "4".into(), String::new(), Page::Volumes),
            ],
        );
    }
}
