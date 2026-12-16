//! Explicit independent requests. Validate the entire group and resolve local
//! image references before any mutation. Once submitted, collect every result.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use futures_util::future::{join_all, try_join_all};

use super::{Connection, Output, TaskRequest, docker, image_to_resolve, parse_task, response};

enum Job {
    Docker(docker::Grouped),
    Task(TaskRequest),
}

fn commands(args: &[String]) -> Result<(Vec<Job>, BTreeSet<String>)> {
    ensure!(
        (1..=8).contains(&args.len()),
        "expected one to eight JSON command arrays",
    );
    let mut tasks = 0;
    let mut jobs = Vec::with_capacity(args.len());
    let mut images = BTreeSet::new();
    for line in args {
        let argv: Vec<String> = serde_json::from_str(line).context("expected a JSON argv array")?;
        if let [verb, rest @ ..] = &argv[..]
            && verb == "task"
        {
            let mut request = parse_task(rest)?;
            ensure!(
                matches!(
                    request,
                    TaskRequest::Run { .. }
                        | TaskRequest::RunPrepared { .. }
                        | TaskRequest::RunPeer { .. },
                ),
                "only task run can be grouped",
            );
            if let Some(image) = image_to_resolve(&mut request) {
                images.insert(image.clone());
            }
            tasks += 1;
            ensure!(
                tasks <= super::MAX_PARALLEL,
                "at most four task runs per group",
            );
            jobs.push(Job::Task(request));
        } else {
            let job = docker::Grouped::parse(&argv)
                .context("parallel accepts exec, unnamed local run --rm, or task run")?;
            jobs.push(Job::Docker(job));
        }
    }
    Ok((jobs, images))
}

// Pin a tag only for this batch. The next batch sees any subsequent retag.
fn resolve_tasks(jobs: &mut [Job], ids: &BTreeMap<String, String>) -> Result<()> {
    for job in jobs {
        if let Job::Task(request) = job {
            if let Some(image) = image_to_resolve(request) {
                *image = ids
                    .get(image.as_str())
                    .context("unresolved task image")?
                    .clone();
            }
            request.validate().map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}

async fn execute(conn: &Connection<'_>, job: Job) -> Result<Output> {
    let output = match job {
        Job::Docker(job) => job.execute(&conn.docker).await?,
        Job::Task(request) => conn.request(request).await?,
    };
    ensure!(
        output.stdout.len() + output.stderr.len() <= 256 * 1024,
        "command exited with {} but exceeded the 256 KiB grouped output limit",
        output.code,
    );
    Ok(output)
}

pub(super) async fn dispatch(conn: &mut Connection<'_>, args: &[String]) -> Result<Output> {
    let (mut jobs, images) = commands(args)?;
    let tasks = jobs.iter().any(|job| matches!(job, Job::Task(_)));
    if tasks {
        let client = conn.ensure_control().await?;
        for job in &jobs {
            if let Job::Task(request) = job {
                client.check_fast_task(request)?;
            }
        }
    }
    let view = &*conn;
    let ids = try_join_all(images.into_iter().map(|tag| async move {
        let id = view.docker.image_id(&tag).await?;
        Ok::<_, anyhow::Error>((tag, id))
    }))
    .await?
    .into_iter()
    .collect();
    resolve_tasks(&mut jobs, &ids)?;
    let answers = join_all(jobs.into_iter().map(|job| execute(view, job))).await;
    if tasks && answers.iter().any(Result::is_err) {
        conn.control = None;
    }
    let replies: Vec<_> = answers
        .into_iter()
        .map(|out| response(out.map(Some)))
        .collect();
    let mut stdout = serde_json::to_vec(&replies)?;
    stdout.push(b'\n');
    Ok(Output {
        code: i32::from(replies.iter().any(|reply| reply.code != 0)),
        stdout,
        stderr: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_or_mutually_dependent_operations_are_rejected_before_submission() {
        let exec = r#"["exec","web","echo","hello"]"#.to_owned();
        let launch = r#"["run","--rm","--pull=never","alpine","true"]"#.to_owned();
        let task = r#"["task","run","busybox","--","id"]"#.to_owned();
        let implicit = r#"["run","--rm","image"]"#.to_owned();
        assert!(
            commands(&[exec.clone(), launch, implicit])
                .unwrap()
                .1
                .is_empty(),
        );
        assert!(
            !commands(&[task.clone(), exec.clone()])
                .unwrap()
                .1
                .is_empty(),
        );
        for bad in [
            "[]",
            "{}",
            r#"["parallel","[]"]"#,
            r#"["exec","-ti","web","sh"]"#,
            r#"["run","--rm","--pull=missing","image"]"#,
            r#"["run","--rm","-d","image"]"#,
            r#"["run","--rm","--pull=never","--name=db","db"]"#,
            r#"["prune"]"#,
            r#"["task","prune"]"#,
            r#"["stop","web"]"#,
        ] {
            assert!(commands(&[exec.clone(), bad.to_owned()]).is_err());
        }
        assert!(commands(&vec![exec; 9]).is_err());
        assert!(commands(&vec![task; 5]).is_err());
    }

    #[test]
    fn prepared_only_groups_need_no_docker_lookups_and_still_obey_the_task_limit() {
        let digest = format!("sha256:{}", "b".repeat(64));
        let line = serde_json::json!(["task", "run", "--prepared", digest, "--", "id"]).to_string();
        let (mut jobs, images) = commands(&vec![line.clone(); 4]).unwrap();
        assert!(images.is_empty());
        resolve_tasks(&mut jobs, &BTreeMap::new()).unwrap();
        assert!(
            jobs.iter()
                .all(|job| matches!(job, Job::Task(TaskRequest::RunPrepared { .. }))),
        );
        assert!(commands(&vec![line; 5]).is_err());
    }

    #[test]
    fn peer_jobs_resolve_only_unprepared_images_and_keep_their_own_network_options() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let prepared = serde_json::json!([
            "task",
            "run",
            "--peer",
            "80",
            "--prepared",
            "--bridge",
            digest,
            "--",
            "id",
        ])
        .to_string();
        let local = r#"["task","run","--fresh-network","--peer","8080","busybox","--","id"]"#;
        let offline = r#"["task","run","busybox","--","id"]"#;
        let (mut jobs, images) = commands(&[prepared, local.into(), offline.into()]).unwrap();
        assert_eq!(images, BTreeSet::from(["busybox".to_owned()]));
        let resolved = format!("sha256:{}", "b".repeat(64));
        let ids = BTreeMap::from([("busybox".to_owned(), resolved.clone())]);
        resolve_tasks(&mut jobs, &ids).unwrap();
        assert!(matches!(
            &jobs[0],
            Job::Task(TaskRequest::RunPeer {
                image, prepared: true, port: 80, bridge: true, fresh: false, ..
            }) if image == &digest,
        ));
        assert!(matches!(
            &jobs[1],
            Job::Task(TaskRequest::RunPeer {
                image, prepared: false, port: 8080, bridge: false, fresh: true, ..
            }) if image == &resolved,
        ));
        assert!(matches!(
            &jobs[2],
            Job::Task(TaskRequest::Run { image, .. }) if image == &resolved,
        ));
        let invalid = r#"["task","run","--peer","0","busybox","--","id"]"#;
        assert!(commands(&[offline.into(), invalid.into()]).is_err());
        assert!(commands(&vec![local.to_owned(); 5]).is_err());
    }

    #[test]
    fn one_resolution_per_tag_is_shared_by_the_whole_validated_batch() {
        let first = r#"["task","run","busybox","--","id"]"#.to_owned();
        let second = r#"["task","run","busybox","--","pwd"]"#.to_owned();
        let (mut jobs, tags) = commands(&[first.clone(), second]).unwrap();
        assert_eq!(tags, BTreeSet::from(["busybox".to_owned()]));
        let digest = format!("sha256:{}", "a".repeat(64));
        let ids = BTreeMap::from([("busybox".to_owned(), digest.clone())]);
        resolve_tasks(&mut jobs, &ids).unwrap();
        for job in &jobs {
            let Job::Task(TaskRequest::Run { image, .. }) = job else {
                panic!("unexpected Docker job");
            };
            assert_eq!(image, &digest);
        }

        let bad = r#"["task","run","busybox","--",""]"#.to_owned();
        let (mut jobs, _) = commands(&[first, bad]).unwrap();
        assert!(resolve_tasks(&mut jobs, &ids).is_err());
    }
}
