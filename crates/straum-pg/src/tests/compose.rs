//! PostgreSQL in Docker for the tests. Each server is one Docker Compose
//! project with its own network and container name, so tests running side
//! by side, and other runs on the same host, never share one. A `Service`
//! says how the server runs; `Stack::start` pipes its Compose file to
//! `docker compose up` and waits for the health check. Every Docker command goes through
//! `docker compose`, which finds the project by its name. Dropping the
//! `Stack` takes the project down.

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The port PostgreSQL listens on inside its container.
const POSTGRES_PORT: u16 = 5432;
/// The one service of each project.
const SERVICE: &str = "postgres";
/// How many one-second health checks a server gets to come up.
const HEALTH_RETRIES: u32 = 120;

/// Numbers the projects this process starts, so their names differ.
static STARTED: AtomicUsize = AtomicUsize::new(0);

/// The PostgreSQL major to test. CI sets `STRAUM_TEST_POSTGRES` to each
/// major Straum supports.
pub(crate) fn tag() -> String {
    let Ok(tag) = std::env::var("STRAUM_TEST_POSTGRES") else {
        return "18".to_owned();
    };
    tag
}

/// How a test's PostgreSQL runs: the tag of the postgres image and what
/// Compose starts it with.
pub(crate) struct Service {
    tag: String,
    password: String,
    entrypoint: Vec<String>,
    command: Vec<String>,
    shm_size_bytes: u64,
}

impl Service {
    /// The postgres image at `tag`, run as the image runs it. The
    /// superuser has `password`, which the server asks for over TCP.
    pub(crate) fn new(tag: &str, password: &str) -> Service {
        Service {
            tag: tag.to_owned(),
            password: password.to_owned(),
            entrypoint: Vec::new(),
            command: Vec::new(),
            shm_size_bytes: 64 << 20,
        }
    }

    /// Runs `arguments` as the container's command.
    pub(crate) fn with_cmd(mut self, arguments: &[&str]) -> Service {
        self.command.clear();
        for argument in arguments {
            self.command.push((*argument).to_owned());
        }
        self
    }

    /// Runs `program` in place of the image's entrypoint.
    pub(crate) fn with_entrypoint(mut self, program: &str) -> Service {
        self.entrypoint = vec![program.to_owned()];
        self
    }

    /// Gives the container `bytes` of shared memory, where Docker's
    /// default is 64 MiB.
    pub(crate) fn with_shm_size(mut self, bytes: u64) -> Service {
        self.shm_size_bytes = bytes;
        self
    }

    /// The Compose file. Docker publishes the port on loopback alone, and
    /// picks its number. The health check goes over TCP: while the image
    /// makes the database, its server listens on the socket alone.
    fn compose_file(&self) -> String {
        format!(
            r#"
services:
  {SERVICE}:
    image: postgres:{tag}
    entrypoint: {entrypoint}
    command: {command}
    environment:
      POSTGRES_PASSWORD: {password}
    shm_size: {shm_size}
    ports: ["127.0.0.1::{POSTGRES_PORT}"]
    healthcheck:
      test: [CMD, pg_isready, -h, 127.0.0.1, -U, postgres]
      interval: 1s
      retries: {HEALTH_RETRIES}
"#,
            tag = self.tag,
            password = self.password,
            entrypoint = list(&self.entrypoint),
            command = list(&self.command),
            shm_size = self.shm_size_bytes,
        )
    }
}

/// `items` as a YAML list. An empty list is null, so the image's own value
/// stays. Compose reads `$NAME` as a variable, and `$$` as a `$`.
fn list(items: &[String]) -> String {
    if items.is_empty() {
        return "null".to_owned();
    }
    format!("{items:?}").replace('$', "$$")
}

/// One Compose project running one PostgreSQL, and its port on the host;
/// dropping it removes the project's container, volumes and network.
pub(crate) struct Stack {
    project: String,
    pub(crate) port: u16,
}

impl Stack {
    /// Starts `service` in a new project and waits until it is healthy.
    pub(crate) fn start(service: &Service) -> Stack {
        let number = STARTED.fetch_add(1, Ordering::Relaxed);
        let project = format!("straum-test-{}-{number}", std::process::id());
        let mut stack = Stack { project, port: 0 };
        let started = up(&stack.project, &service.compose_file());
        // A failed start leaves the project behind until `stack` drops.
        assert!(
            started.status.success(),
            "docker compose up: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        stack.port = published_port(&stack.project);
        stack
    }

    /// `command` in the PostgreSQL container, with no terminal, for the
    /// caller to give a stdin and run.
    pub(crate) fn exec_command(&self, command: &[&str]) -> Command {
        let mut exec = Command::new("docker");
        exec.args(["compose", "-p", &self.project, "exec", "-T", SERVICE])
            .args(command);
        exec
    }

    /// What `command` prints, run in the container.
    pub(crate) fn exec(&self, command: &[&str]) -> Output {
        self.exec_command(command)
            .stdin(Stdio::null())
            .output()
            .expect("docker compose runs")
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // Compose finds a project's parts by its name, with no file.
        let _ = Command::new("docker")
            .args(["compose", "-p", &self.project, "down"])
            .args(["--volumes", "--remove-orphans"])
            .output();
    }
}

/// Runs `docker compose up` on the Compose file `compose`, read from
/// stdin, and waits for the health check.
fn up(project: &str, compose: &str) -> Output {
    let mut child = Command::new("docker")
        .args([
            "compose", "-p", project, "-f", "-", "up", "--detach", "--wait",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("docker compose runs");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(compose.as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// The host port Docker published project `project`'s 5432 on.
fn published_port(project: &str) -> u16 {
    let printed = Command::new("docker")
        .args(["compose", "-p", project, "port", SERVICE])
        .arg(POSTGRES_PORT.to_string())
        .output()
        .expect("docker compose runs");
    let text = String::from_utf8(printed.stdout).unwrap();
    // As `127.0.0.1:55271`.
    let Some(line) = text.lines().next() else {
        panic!("docker compose port in {project} printed nothing");
    };
    let Some((_, port)) = line.rsplit_once(':') else {
        panic!("docker compose port in {project}: {line}");
    };
    port.parse().unwrap()
}
