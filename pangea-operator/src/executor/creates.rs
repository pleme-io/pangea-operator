use std::sync::Arc;

use async_trait::async_trait;
use magma_apply::checkpoint::{CheckpointError, CheckpointSink};
use magma_apply::cursor::ApplyCursor;
use magma_apply::intent::{Answer, Intent};
use magma_types::{Action, InstanceStatus, Plan, State, StateInstance};
use tokio::sync::Mutex;

use crate::error::Result;

#[async_trait]
pub trait CreateStore: Send + Sync {
    async fn put(&self, schema: &str, template: &str, open: &[Intent]) -> Result<()>;
    async fn get(&self, schema: &str, template: &str) -> Result<Vec<Intent>>;
}

#[async_trait]
impl CreateStore for crate::backend::ArtifactStore {
    async fn put(&self, schema: &str, template: &str, open: &[Intent]) -> Result<()> {
        self.put_open_creates(schema, template, open).await
    }
    async fn get(&self, schema: &str, template: &str) -> Result<Vec<Intent>> {
        self.get_open_creates(schema, template).await
    }
}

#[async_trait]
pub trait Saver: CheckpointSink {
    async fn save(
        &self,
        state: &State,
        cursor: &ApplyCursor,
    ) -> std::result::Result<(), CheckpointError>;
    fn due(&self) -> bool;
}

pub struct RecordingSink<'a, S: Saver> {
    saver: &'a S,
    store: Arc<dyn CreateStore>,
    schema: String,
    template: String,
    save_each_up_to: usize,
    open: Mutex<Vec<Intent>>,
}

impl<'a, S: Saver> RecordingSink<'a, S> {
    pub async fn load(
        saver: &'a S,
        store: Arc<dyn CreateStore>,
        schema: &str,
        template: &str,
        save_each_up_to: usize,
    ) -> Result<Self> {
        let open = store.get(schema, template).await?;
        Ok(Self {
            saver,
            store,
            schema: schema.to_string(),
            template: template.to_string(),
            save_each_up_to,
            open: Mutex::new(open),
        })
    }

    async fn write(&self, open: &[Intent]) -> std::result::Result<(), CheckpointError> {
        self.store
            .put(&self.schema, &self.template, open)
            .await
            .map_err(|e| {
                CheckpointError::new(format!(
                    "write down a create ({}/{}): {e}",
                    self.schema, self.template
                ))
            })
    }
}

#[async_trait]
impl<S: Saver> CheckpointSink for RecordingSink<'_, S> {
    async fn checkpoint(
        &self,
        state: &State,
        cursor: &ApplyCursor,
    ) -> std::result::Result<(), CheckpointError> {
        self.saver.checkpoint(state, cursor).await
    }

    async fn sending(&self, intent: &Intent) -> std::result::Result<(), CheckpointError> {
        let mut open = self.open.lock().await;
        let mut next = open.clone();
        next.retain(|i| i.address != intent.address);
        next.push(intent.clone());
        self.write(&next).await?;
        *open = next;
        Ok(())
    }

    async fn answered(
        &self,
        intent: &Intent,
        answer: Answer,
        state: &State,
        cursor: &ApplyCursor,
    ) -> std::result::Result<(), CheckpointError> {
        let mut open = self.open.lock().await;
        let before = open.len();
        match answer {
            Answer::Unknown => return Ok(()),
            Answer::NotMade => open.retain(|i| i != intent),
            Answer::Made => {
                if state.resources.len() > self.save_each_up_to && !self.saver.due() {
                    return Ok(());
                }
                self.saver.save(state, cursor).await?;
                open.retain(|i| !i.is_answered_by(state));
            }
        }
        if open.len() == before {
            return Ok(());
        }
        self.write(&open).await
    }
}

fn is_finished(row: &StateInstance) -> bool {
    row.status == InstanceStatus::Ready
}

pub fn drop_creates_already_made(plan: &mut Plan, state: &State) -> Vec<String> {
    let mut made = Vec::new();
    plan.resource_changes.retain(|c| {
        let there = c.action == Action::Create
            && state
                .resources
                .iter()
                .any(|r| r.address == c.address && r.instances.first().is_some_and(is_finished));
        if there {
            made.push(c.address.to_string());
        }
        !there
    });
    made
}
