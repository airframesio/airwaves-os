//! Read status files and counters from inside an app's container, for apps
//! (ADS-B network clients) that report their state only there.
use super::*;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use std::time::Duration;

/// Status files are small; stop reading past this.
const EXEC_OUTPUT_LIMIT: usize = 256 * 1024;

impl DockerAdapter {
    /// Run a fixed command in a running container and return what it wrote
    /// to stdout, cut at 256 KB. Fails when the command exits nonzero, and
    /// gives up after `timeout`. Only for the
    /// manager's own status commands; never pass anything a person typed.
    pub async fn exec_output(
        &self,
        container: &str,
        cmd: &[&str],
        timeout: Duration,
    ) -> Result<String, AppError> {
        let run = async {
            let exec = self
                .client
                .create_exec(
                    container,
                    CreateExecOptions {
                        cmd: Some(cmd.to_vec()),
                        attach_stdout: Some(true),
                        attach_stderr: Some(false),
                        ..Default::default()
                    },
                )
                .await?;
            let mut out = Vec::new();
            if let StartExecResults::Attached { mut output, .. } = self
                .client
                .start_exec(&exec.id, Some(StartExecOptions { detach: false, ..Default::default() }))
                .await?
            {
                while let Some(msg) = output.next().await {
                    if let LogOutput::StdOut { message } = msg? {
                        out.extend_from_slice(&message);
                        if out.len() >= EXEC_OUTPUT_LIMIT {
                            out.truncate(EXEC_OUTPUT_LIMIT);
                            break;
                        }
                    }
                }
            }
            // A command that failed (a status file that isn't there) is no
            // reading, not an empty one. No exit code yet means it was cut at
            // the size limit while still writing.
            if let Some(code) = self.client.inspect_exec(&exec.id).await?.exit_code.filter(|c| *c != 0) {
                return Err(AppError::Internal(format!("{} exited with {code} in {container}", cmd[0])));
            }
            Ok::<_, AppError>(String::from_utf8_lossy(&out).into_owned())
        };
        tokio::time::timeout(timeout, run)
            .await
            .map_err(|_| AppError::Internal(format!("{container} did not answer in time")))?
    }

    /// Bytes a running container has received and sent on all its networks
    /// since it started (one quick sample, no CPU measurement).
    pub async fn network_bytes(&self, container: &str) -> Result<(u64, u64), AppError> {
        let mut stream = self.client.stats(
            container,
            Some(StatsOptions {
                stream: false,
                one_shot: true,
            }),
        );
        let Some(sample) = stream.next().await else {
            return Err(AppError::Internal(format!("{container} has no statistics")));
        };
        let sample = sample?;
        Ok(sample
            .networks
            .as_ref()
            .map(|networks| {
                networks.values().fold((0_u64, 0_u64), |(rx, tx), n| {
                    (
                        rx.saturating_add(n.rx_bytes.unwrap_or(0)),
                        tx.saturating_add(n.tx_bytes.unwrap_or(0)),
                    )
                })
            })
            .unwrap_or((0, 0)))
    }
}
