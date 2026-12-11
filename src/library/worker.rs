use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};

use crate::database::Database;

type Job = Box<dyn FnOnce(&mut Option<Database>, &Path) + Send + 'static>;

pub(crate) struct DatabaseWorker {
    sender: Option<SyncSender<Job>>,
    workers: Vec<JoinHandle<()>>,
}

impl DatabaseWorker {
    pub(crate) fn new(path: PathBuf, worker_count: usize, queue_capacity: usize) -> Result<Self> {
        if worker_count == 0 || queue_capacity == 0 {
            bail!("Database worker count and queue capacity must both be greater than zero");
        }

        let (sender, receiver) = mpsc::sync_channel::<Job>(queue_capacity);
        let receiver = Arc::new(Mutex::new(receiver));
        let mut workers = Vec::with_capacity(worker_count);

        for index in 0..worker_count {
            let worker_receiver = Arc::clone(&receiver);
            let worker_path = path.clone();
            let worker = thread::Builder::new()
                .name(format!("neyva-database-{index}"))
                .spawn(move || {
                    let mut database = None;
                    loop {
                        let message = {
                            let receiver = worker_receiver
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            receiver.recv()
                        };
                        let Ok(job) = message else {
                            break;
                        };
                        job(&mut database, &worker_path);
                    }
                })
                .context("Failed to start a database worker")?;
            workers.push(worker);
        }

        tracing::info!(worker_count, queue_capacity, "Database worker pool started");

        Ok(Self {
            sender: Some(sender),
            workers,
        })
    }

    pub(crate) fn submit<T, F>(
        &self,
        operation: F,
    ) -> Result<Receiver<std::result::Result<T, String>>>
    where
        T: Send + 'static,
        F: FnOnce(&mut Database) -> Result<T> + Send + 'static,
    {
        let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
        let job = Box::new(move |database: &mut Option<Database>, path: &Path| {
            if database.is_none() {
                let started = Instant::now();
                match Database::open(path) {
                    Ok(opened) => {
                        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                        tracing::debug!(elapsed_ms, "Database worker connection opened");
                        *database = Some(opened);
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "Could not open database worker connection");
                        let _ = reply_sender.send(Err(format!("{error:#}")));
                        return;
                    }
                }
            }

            let started = Instant::now();
            let result = database
                .as_mut()
                .ok_or_else(|| anyhow!("Database worker could not initialize its connection"))
                .and_then(operation)
                .map_err(|error| format!("{error:#}"));
            match &result {
                Ok(_) => {
                    let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    if elapsed_ms >= 250 {
                        tracing::debug!(elapsed_ms, "Database operation completed slowly");
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "Database operation failed");
                }
            }
            let _ = reply_sender.send(result);
        });

        let sender = self
            .sender
            .as_ref()
            .context("Database worker pool is shutting down")?;
        sender.try_send(job).map_err(|error| match error {
            TrySendError::Full(_) => {
                tracing::warn!(
                    state = "full",
                    "Database worker queue rejected an operation"
                );
                anyhow!("Database worker queue is full; retry the operation shortly")
            }
            TrySendError::Disconnected(_) => {
                tracing::warn!(
                    state = "stopped",
                    "Database worker queue rejected an operation"
                );
                anyhow!("Database worker pool has stopped")
            }
        })?;

        Ok(reply_receiver)
    }
}

impl Drop for DatabaseWorker {
    fn drop(&mut self) {
        drop(self.sender.take());
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                tracing::error!("Database worker thread panicked");
            }
        }
        tracing::debug!("Database worker pool stopped");
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use tempfile::tempdir;

    use super::DatabaseWorker;
    use crate::database::DATABASE_SCHEMA_VERSION;

    #[test]
    fn database_worker_opens_and_reuses_a_database_connection() -> Result<()> {
        let directory = tempdir()?;
        let worker = DatabaseWorker::new(directory.path().join("library.sqlite3"), 1, 4)?;

        let first = worker
            .submit(|database| database.library_counts())?
            .recv()
            .map_err(|error| anyhow::anyhow!(error))?
            .map_err(anyhow::Error::msg)?;
        let second = worker
            .submit(|database| database.schema_version())?
            .recv()
            .map_err(|error| anyhow::anyhow!(error))?
            .map_err(anyhow::Error::msg)?;

        assert_eq!(first, (0, 0, 0, 0));
        assert_eq!(second, DATABASE_SCHEMA_VERSION);
        Ok(())
    }
}
