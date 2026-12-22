//! The states of Docker containers, from `docker inspect`.

use serde::{Deserialize, Serialize};
use std::process::Command;
use std::time::Duration;

use crate::exec::{CannotRun, run_with_limit};

/// What Docker says of a container.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerState {
    Found(Container),
    Gone,
    /// Docker is not running, or is still starting.
    NoAnswer(String),
    /// Docker cannot be asked, as when it is not installed.
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Container {
    pub status: String,
    pub exit_code: i64,
    pub out_of_memory: bool,
    /// Set only for a container with a health check.
    pub health: Option<String>,
}

impl Container {
    /// Whether it ran and stopped, or failed to start.
    pub fn ended(&self) -> bool {
        matches!(self.status.as_str(), "exited" | "dead") || self.failed_to_start()
    }

    /// Docker leaves a container it could not start as created, with the status of the failure.
    fn failed_to_start(&self) -> bool {
        self.status == "created" && self.exit_code != 0
    }
}

impl ContainerState {
    /// What `docker inspect` said, from whether it succeeded and what it printed.
    fn parse(ok: bool, stdout: &str, stderr: &str) -> ContainerState {
        if ok {
            let state: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_default();
            let Some(status) = state["Status"].as_str() else {
                let text = format!("docker inspect printed no state: {}", stdout.trim());
                return ContainerState::Failed(text);
            };
            return ContainerState::Found(Container {
                status: status.to_string(),
                exit_code: state["ExitCode"].as_i64().unwrap_or_default(),
                out_of_memory: state["OOMKilled"].as_bool().unwrap_or_default(),
                health: state["Health"]["Status"]
                    .as_str()
                    .filter(|health| !matches!(*health, "" | "none"))
                    .map(str::to_string),
            });
        }
        let error = stderr.trim().to_string();
        let lower = error.to_lowercase();
        let says = |texts: &[&str]| texts.iter().any(|text| lower.contains(text));
        // The error for a missing socket also says "no such file".
        if says(&["no such container", "no such object"]) {
            return ContainerState::Gone;
        }
        let down = says(&[
            "cannot connect to the docker daemon",
            "failed to connect to the docker api",
            "error during connect",
            "request returned 5",
        ]);
        match down && !says(&["permission denied", "access is denied"]) {
            true => ContainerState::NoAnswer(error),
            false => ContainerState::Failed(format!("docker inspect failed: {error}")),
        }
    }

    /// The state of container `name` as people read it, as in `db exited (status 1)`.
    pub fn describe(&self, name: &str) -> String {
        let container = match self {
            ContainerState::Found(container) => container,
            ContainerState::Gone => return format!("{name} is gone"),
            ContainerState::NoAnswer(e) => return format!("Docker is not answering: {e}"),
            ContainerState::Failed(e) => return e.clone(),
        };
        let memory = match container.out_of_memory {
            true => ", out of memory",
            false => "",
        };
        let ending = format!("(status {}{memory})", container.exit_code);
        match (container.status.as_str(), &container.health) {
            _ if container.failed_to_start() => format!("{name} did not start {ending}"),
            _ if container.ended() => format!("{name} exited {ending}"),
            ("restarting", _) => format!("{name} is restarting {ending}"),
            (status, Some(health)) => format!("{name} is {status} ({health})"),
            (status, None) => format!("{name} is {status}"),
        }
    }
}

/// The state of each container in `names`, with at most `limit` for each `docker` call.
pub fn states(names: &[String], limit: Duration) -> Vec<(String, ContainerState)> {
    let mut states: Vec<(String, ContainerState)> = Vec::new();
    for name in names {
        let state = match states.last() {
            // The next container would only wait out the same limit.
            Some((_, silent @ ContainerState::NoAnswer(_))) => silent.clone(),
            _ => state(name, limit),
        };
        states.push((name.clone(), state));
    }
    states
}

fn state(name: &str, limit: Duration) -> ContainerState {
    let mut command = Command::new("docker");
    command.args(["inspect", "--type", "container"]);
    command.args(["--format", "{{json .State}}", "--", name]);
    match run_with_limit(command, limit) {
        Ok(output) => ContainerState::parse(
            output.status.success(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        ),
        Err(e) if e.is::<CannotRun>() => {
            ContainerState::Failed(format!("{e}. Is docker installed and on the PATH?"))
        }
        Err(e) => ContainerState::NoAnswer(format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_report_their_state() {
        let found = |json: &str| ContainerState::parse(true, json, "");
        let ended = |state: &ContainerState| match state {
            ContainerState::Found(container) => container.ended(),
            other => panic!("{other:?}"),
        };
        for (json, text, over) in [
            (
                r#"{"Status":"exited","OOMKilled":true,"ExitCode":137}"#,
                "db exited (status 137, out of memory)",
                true,
            ),
            (
                r#"{"Status":"created","ExitCode":127,"Error":"runc create failed"}"#,
                "db did not start (status 127)",
                true,
            ),
            (
                r#"{"Status":"created","ExitCode":0}"#,
                "db is created",
                false,
            ),
            (
                r#"{"Status":"restarting","Running":true,"ExitCode":4}"#,
                "db is restarting (status 4)",
                false,
            ),
            (
                r#"{"Status":"running","ExitCode":0,"Health":{"Status":"starting","Log":[]}}"#,
                "db is running (starting)",
                false,
            ),
            (
                r#"{"Status":"running","ExitCode":0,"Health":{"Status":"none"}}"#,
                "db is running",
                false,
            ),
        ] {
            let state = found(json);
            assert_eq!(state.describe("db"), text);
            assert_eq!(ended(&state), over, "{json}");
        }
        assert!(matches!(found("[]"), ContainerState::Failed(_)));
    }

    #[test]
    fn docker_errors_tell_a_missing_container_from_a_missing_docker() {
        let failed = |stderr: &str| ContainerState::parse(false, "\n", stderr);
        assert_eq!(
            failed("Error response from daemon: No such container: db\n"),
            ContainerState::Gone
        );
        for down in [
            "failed to connect to the docker API at unix:///x.sock; check if the path is correct \
             and if the daemon is running: dial unix /x.sock: connect: no such file or directory",
            "Cannot connect to the Docker daemon at tcp://127.0.0.1:1. Is the docker daemon running?",
        ] {
            assert_eq!(failed(down), ContainerState::NoAnswer(down.into()));
        }
        // Waiting does not fix these.
        for denied in [
            "permission denied while trying to connect to the docker API at \
             unix:///var/run/docker.sock",
            "error during connect: Get \"http://%2F%2F.%2Fpipe%2Fdocker_engine/v1.48/info\": open \
             //./pipe/docker_engine: Access is denied.",
        ] {
            assert!(matches!(failed(denied), ContainerState::Failed(_)));
        }
    }
}
