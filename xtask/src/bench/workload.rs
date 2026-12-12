use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, ensure};

use super::{
    docker::{Docker, LONG, SHORT},
    parse,
};

pub const PREFIX: &str = "wisp-bench-";
pub const PROJECT: &str = "wisp-bench-compose";
pub const IMAGES: [&str; 4] = [
    "postgres:16-alpine",
    "redis:7-alpine",
    "node:22-alpine",
    "alpine:3.20",
];

const COMPOSE: &str = r#"name: wisp-bench-compose
services:
  db:
    image: postgres:16-alpine
    environment:
      POSTGRES_PASSWORD: wisp-bench
    volumes:
      - pgdata:/var/lib/postgresql/data
  cache:
    image: redis:7-alpine
    volumes:
      - redisdata:/data
  app:
    image: node:22-alpine
    depends_on:
      - db
      - cache
    command:
      - node
      - -e
      - |
        const net = require('net');
        const http = require('http');
        http.createServer((req, res) => res.end('ok')).listen(3000);
        setInterval(() => {
          for (const [port, host] of [[6379, 'cache'], [5432, 'db']]) {
            const socket = net.connect(port, host, () => socket.end(port === 6379 ? 'PING\r\n' : ''));
            socket.on('error', () => {});
          }
        }, 1000);
volumes:
  pgdata:
  redisdata:
"#;

/// A build that writes 1 GiB into a layer and compresses it, so the engine's page cache and
/// memory grow the way a large build makes them grow.
fn dockerfile(marker: &str) -> String {
    format!(
        "FROM alpine:3.20\n\
         RUN echo {marker} && head -c 1073741824 /dev/urandom > /blob && sha256sum /blob > /blob.sha256\n\
         RUN echo {marker} && gzip -1 -c /blob | wc -c > /blob.gz.size\n",
    )
}

pub struct Workloads {
    compose_file: String,
    context: PathBuf,
    marker: String,
}

pub fn build_tag(run: usize) -> String {
    format!("{PREFIX}build:run{run}")
}

impl Workloads {
    pub fn new(dir: &Path, marker: &str) -> anyhow::Result<Self> {
        let context = dir.join("build");
        std::fs::create_dir_all(&context)
            .with_context(|| format!("cannot create {}", context.display()))?;
        let compose_file = dir.join("compose.yaml");
        std::fs::write(&compose_file, COMPOSE)?;
        Ok(Self {
            compose_file: compose_file
                .to_str()
                .context("the compose file path is not UTF-8")?
                .to_owned(),
            context,
            marker: marker.to_owned(),
        })
    }

    pub fn pull(&self, docker: &Docker) -> anyhow::Result<()> {
        for image in IMAGES {
            docker.run(&["pull", "--quiet", image], LONG)?;
        }
        Ok(())
    }

    fn compose<'a>(&'a self, args: &[&'a str]) -> Vec<&'a str> {
        let mut all = vec!["compose", "-p", PROJECT, "-f", self.compose_file.as_str()];
        all.extend_from_slice(args);
        all
    }

    pub fn compose_up(&self, docker: &Docker) -> anyhow::Result<()> {
        docker.run(&self.compose(&["up", "-d", "--pull", "never"]), LONG)?;
        Ok(())
    }

    pub fn compose_down(&self, docker: &Docker) -> anyhow::Result<()> {
        docker.run(&self.compose(&["down", "-v", "-t", "10"]), LONG)?;
        Ok(())
    }

    /// The memory `docker stats` reports for each of the stack's containers.
    pub fn container_memory(&self, docker: &Docker) -> anyhow::Result<Vec<(String, u64)>> {
        let listing = docker.run(
            &[
                "stats",
                "--no-stream",
                "--format",
                "{{.Name}}\t{{.MemUsage}}",
            ],
            SHORT,
        )?;
        Ok(listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(name, _)| name.starts_with(PROJECT))
            .filter_map(|(name, usage)| Some((name.to_owned(), parse::mem_usage(usage)?)))
            .collect())
    }

    fn run_marker(&self, run: usize) -> String {
        format!("{}-run{run}", self.marker)
    }

    pub fn build(&self, docker: &Docker, run: usize) -> anyhow::Result<Duration> {
        std::fs::write(
            self.context.join("Dockerfile"),
            dockerfile(&self.run_marker(run)),
        )?;
        let context = self
            .context
            .to_str()
            .context("the build context is not UTF-8")?;
        docker.timed(
            &[
                "build",
                "--progress",
                "plain",
                "--pull=false",
                "-t",
                &build_tag(run),
                context,
            ],
            LONG,
        )
    }

    /// Removes the image and exactly the build cache records this run's build created.
    pub fn remove_build(&self, docker: &Docker, run: usize) -> anyhow::Result<()> {
        docker.run(&["image", "rm", &build_tag(run)], SHORT)?;
        let listing = docker.run(&["buildx", "du", "--verbose"], SHORT)?;
        for id in parse::cache_ids_with(&listing, &self.run_marker(run)) {
            docker.run(
                &[
                    "buildx",
                    "prune",
                    "--force",
                    "--filter",
                    &format!("id={id}"),
                ],
                SHORT,
            )?;
        }
        let left = docker.run(&["buildx", "du", "--verbose"], SHORT)?;
        ensure!(
            parse::cache_ids_with(&left, &self.run_marker(run)).is_empty(),
            "build cache records of {} are still there",
            build_tag(run),
        );
        Ok(())
    }
}

/// The names of everything an engine holds, to prove what the benchmark added and removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub containers: BTreeSet<String>,
    pub running: BTreeSet<String>,
    pub images: BTreeSet<String>,
    pub volumes: BTreeSet<String>,
    pub networks: BTreeSet<String>,
}

impl Inventory {
    pub fn read(docker: &Docker) -> anyhow::Result<Self> {
        let list = |args: &[&str]| docker.run(args, SHORT).map(|text| parse::lines(&text));
        Ok(Self {
            containers: list(&["ps", "--all", "--format", "{{.Names}}"])?,
            running: list(&["ps", "--format", "{{.Names}}"])?,
            images: list(&["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"])?,
            volumes: list(&["volume", "ls", "--format", "{{.Name}}"])?,
            networks: list(&["network", "ls", "--format", "{{.Name}}"])?,
        })
    }

    /// Names with the benchmark's prefix, which must not exist before or after a run.
    pub fn benchmark_leftovers(&self) -> Vec<String> {
        [
            &self.containers,
            &self.images,
            &self.volumes,
            &self.networks,
        ]
        .into_iter()
        .flatten()
        .filter(|name| name.starts_with(PREFIX))
        .cloned()
        .collect()
    }
}

/// The pulled images the engine did not have before, the only ones cleanup may remove.
pub fn images_added(before: &Inventory) -> Vec<&'static str> {
    IMAGES
        .into_iter()
        .filter(|image| !before.images.contains(*image))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_the_benchmark_names_has_the_prefix() {
        assert!(PROJECT.starts_with(PREFIX));
        assert!(build_tag(2).starts_with(PREFIX));
        assert!(COMPOSE.starts_with(&format!("name: {PROJECT}\n")));
        for image in IMAGES {
            assert!(COMPOSE.contains(image) || dockerfile("m").contains(image));
        }
    }

    #[test]
    fn each_run_builds_without_the_previous_runs_cache() {
        assert_ne!(dockerfile("a-run1"), dockerfile("a-run2"));
        assert_eq!(dockerfile("x").matches("echo x &&").count(), 2);
    }

    #[test]
    fn only_new_images_and_prefixed_names_are_ours() {
        let before = Inventory {
            images: BTreeSet::from(["postgres:16-alpine".to_owned(), "mine:1".to_owned()]),
            ..Inventory::default()
        };
        assert_eq!(
            images_added(&before),
            vec!["redis:7-alpine", "node:22-alpine", "alpine:3.20"],
        );
        let after = Inventory {
            containers: BTreeSet::from([
                "filehoster-db".to_owned(),
                "wisp-bench-compose-db-1".to_owned(),
            ]),
            volumes: BTreeSet::from(["wisp-bench-compose_pgdata".to_owned()]),
            ..before
        };
        assert_eq!(
            after.benchmark_leftovers(),
            vec![
                "wisp-bench-compose-db-1".to_owned(),
                "wisp-bench-compose_pgdata".to_owned(),
            ],
        );
    }
}
