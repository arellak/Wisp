use std::collections::HashMap;

use crate::{
    services::docker::{ContainerOp, Target},
    state::resources::{Container, ContainerState, ImageEntry, format},
    ui,
};

const NAMED: usize = 3;

/// Which containers a bulk action touches: the selected ones it applies to, so "Stop" on a mixed
/// selection stops the running ones and leaves the others alone.
/// Nothing applies to a container while an action Wisp asked for is still under way (GH-286).
pub fn op_applies(op: ContainerOp, container: &Container) -> bool {
    container.transition.is_none() && state_applies(op, container.state)
}

fn state_applies(op: ContainerOp, state: ContainerState) -> bool {
    use ContainerState as S;
    match op {
        ContainerOp::Start => matches!(state, S::Created | S::Exited | S::Dead),
        ContainerOp::Stop => matches!(state, S::Running | S::Restarting | S::Paused),
        ContainerOp::Restart => {
            matches!(state, S::Running | S::Restarting | S::Created | S::Exited)
        }
        ContainerOp::Pause => state == S::Running,
        ContainerOp::Unpause => state == S::Paused,
        ContainerOp::Remove { .. } => state != S::Removing,
    }
}

pub fn targets(op: ContainerOp, selected: &[Container]) -> Vec<Target> {
    selected
        .iter()
        .filter(|container| op_applies(op, container))
        .map(|container| Target {
            id: container.id.clone(),
            name: container.name.clone(),
        })
        .collect()
}

/// "web, db and 3 more".
pub fn names<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.into_iter().collect();
    match names.len() {
        0 => String::new(),
        n if n <= NAMED => match names.split_last() {
            Some((last, [])) => (*last).to_owned(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
            None => String::new(),
        },
        n => format!("{} and {} more", names[..NAMED].join(", "), n - NAMED),
    }
}

pub fn container_selection(selected: &[Container]) -> ui::ContainerSelection {
    let any = |op| selected.iter().any(|c| op_applies(op, c));
    ui::ContainerSelection {
        count: count(selected.len()),
        names: names(selected.iter().map(|c| c.name.as_str())).into(),
        can_start: any(ContainerOp::Start),
        can_stop: any(ContainerOp::Stop),
        can_restart: any(ContainerOp::Restart),
        can_pause: any(ContainerOp::Pause),
        can_unpause: any(ContainerOp::Unpause),
        can_remove: any(ContainerOp::Remove { volumes: false }),
    }
}

pub fn image_selection(selected: &[ImageEntry]) -> ui::ImageSelection {
    let reference = match selected {
        [one] => one.reference(),
        _ => "",
    };
    ui::ImageSelection {
        count: count(selected.len()),
        names: names(selected.iter().map(ImageEntry::reference)).into(),
        reference: reference.into(),
        in_use: count(selected.iter().filter(|image| image.containers > 0).count()),
    }
}

/// What `docker image prune` (dangling) and `docker image prune -a` (unused) would remove. Sizes
/// add up each image's full size, so layers shared with kept images make this an upper bound.
pub fn prune_estimate(images: &[ImageEntry]) -> ui::PruneEstimate {
    let mut unused: HashMap<&str, (i64, bool)> = HashMap::new();
    for image in images.iter().filter(|image| image.containers == 0) {
        unused.insert(&image.id, (image.size, image.is_dangling()));
    }
    let dangling: Vec<i64> = unused
        .values()
        .filter(|(_, dangling)| *dangling)
        .map(|(size, _)| *size)
        .collect();
    ui::PruneEstimate {
        dangling_count: count(dangling.len()),
        dangling_size: format::size(dangling.iter().sum()).into(),
        unused_count: count(unused.len()),
        unused_size: format::size(unused.values().map(|(size, _)| size).sum()).into(),
    }
}

/// "12 containers, 5 running".
pub fn stats(
    noun: &str,
    total: usize,
    shown: usize,
    active: usize,
    active_label: &str,
) -> ui::ListStats {
    let plural = if total == 1 { "" } else { "s" };
    ui::ListStats {
        total: count(total),
        shown: count(shown),
        active: count(active),
        summary: format!("{total} {noun}{plural}, {active} {active_label}").into(),
    }
}

pub fn count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(name: &str, state: ContainerState) -> Container {
        Container {
            id: format!("id-{name}"),
            name: name.to_owned(),
            image: "alpine".to_owned(),
            image_id: "sha256:a".to_owned(),
            oom_killed: false,
            state,
            status: String::new(),
            created: 0,
            ports: Vec::new(),
            compose: None,
            volumes: Vec::new(),
            transition: None,
        }
    }

    fn image(id: &str, repository: &str, size: i64, containers: usize) -> ImageEntry {
        ImageEntry {
            key: format!("{repository}:{id}"),
            id: id.to_owned(),
            repository: repository.to_owned(),
            tag: if repository == "<none>" {
                "<none>"
            } else {
                "latest"
            }
            .to_owned(),
            created: 0,
            size,
            containers,
        }
    }

    #[test]
    fn bulk_actions_target_the_containers_they_apply_to() {
        let selected = [
            container("web", ContainerState::Running),
            container("db", ContainerState::Exited),
            container("cache", ContainerState::Paused),
        ];
        let names =
            |op| -> Vec<String> { targets(op, &selected).into_iter().map(|t| t.name).collect() };
        assert_eq!(names(ContainerOp::Start), ["db"]);
        assert_eq!(names(ContainerOp::Stop), ["web", "cache"]);
        assert_eq!(names(ContainerOp::Restart), ["web", "db"]);
        assert_eq!(names(ContainerOp::Pause), ["web"]);
        assert_eq!(names(ContainerOp::Unpause), ["cache"]);
        assert_eq!(names(ContainerOp::Remove { volumes: true }).len(), 3);
    }

    #[test]
    fn enablement_follows_the_selection() {
        let none = container_selection(&[]);
        assert_eq!(none.count, 0);
        assert!(!none.can_start && !none.can_stop && !none.can_remove);

        let running = container_selection(&[container("web", ContainerState::Running)]);
        assert!(running.can_stop && running.can_pause && running.can_restart);
        assert!(!running.can_start && !running.can_unpause);
        assert_eq!(running.names, "web");

        let exited = container_selection(&[
            container("a", ContainerState::Exited),
            container("b", ContainerState::Created),
        ]);
        assert!(exited.can_start && exited.can_remove && exited.can_restart);
        assert!(!exited.can_stop && !exited.can_pause);
        assert_eq!(exited.count, 2);

        let removing = container_selection(&[container("x", ContainerState::Removing)]);
        assert!(!removing.can_remove && !removing.can_start);
    }

    #[test]
    fn stats_summarize_the_list() {
        assert_eq!(
            stats("image", 1, 1, 0, "in use").summary,
            "1 image, 0 in use",
        );
        assert_eq!(
            stats("container", 12, 4, 5, "running").summary,
            "12 containers, 5 running",
        );
    }

    #[test]
    fn names_are_shortened() {
        assert_eq!(names(["a"]), "a");
        assert_eq!(names(["a", "b"]), "a and b");
        assert_eq!(names(["a", "b", "c"]), "a, b and c");
        assert_eq!(names(["a", "b", "c", "d", "e"]), "a, b, c and 2 more");
    }

    #[test]
    fn image_selection_reports_the_single_reference_and_users() {
        let dangling = image("sha256:d", "<none>", 10, 0);
        let used = image("sha256:u", "nginx", 100, 2);
        let one = image_selection(std::slice::from_ref(&dangling));
        assert_eq!(one.reference, "sha256:d");
        assert_eq!(one.in_use, 0);
        let two = image_selection(&[dangling, used]);
        assert_eq!(two.reference, "");
        assert_eq!(two.in_use, 1);
        assert_eq!(two.count, 2);
    }

    #[test]
    fn prune_estimates_count_each_unused_image_once() {
        let images = [
            image("sha256:d", "<none>", 1_000_000, 0),
            image("sha256:a", "alpine", 7_000_000, 0),
            image("sha256:a", "alpine-copy", 7_000_000, 0),
            image("sha256:n", "nginx", 190_000_000, 1),
        ];
        let estimate = prune_estimate(&images);
        assert_eq!(estimate.dangling_count, 1);
        assert_eq!(estimate.dangling_size, "1.00MB");
        assert_eq!(estimate.unused_count, 2);
        assert_eq!(estimate.unused_size, "8.00MB");
    }
}
