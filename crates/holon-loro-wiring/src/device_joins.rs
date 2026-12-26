//! The `device` operations of a session: the pairing of [`DevicePairing`], with
//! its join run by the [`JoinNet`].

use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context as _;
use async_trait::async_trait;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use futures::future::Shared;
use holon::api::BackendEngine;
use holon::di::LateRef;
use holon_api::DeviceJoins;
use holon_api::EntityName;
use holon_api::JoinEnd;
use holon_api::OpOrigin;
use holon_api::Operation;
use holon_api::OperationDescriptor;
use holon_api::Secret;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::Result;
use holon_filesystem::FileSyncHold;
use holon_loro::device_pairing_op::__operations_device_join_operations;
use holon_loro::device_pairing_op::DEVICE_ENTITY;
use holon_loro::device_pairing_op::DeviceJoinOperations;
use holon_loro::device_pairing_op::DevicePairing;
use holon_loro::device_pairing_op::OwnerCopy;

use crate::join_net::JoinNet;
use crate::join_net::JoinSteps;

struct PairingSteps {
    pairing: Arc<DevicePairing>,
    engine: LateRef<BackendEngine>,
}

impl PairingSteps {
    /// A plan runs alone: every write admitted before it has ended, and every
    /// later one waits.
    async fn exchange_alone(&self, copy: OwnerCopy) -> anyhow::Result<Value> {
        let engine = self.engine.get("device.pair_exchange").await?;
        let name = Value::String(copy.stamp().to_string());
        let answered = self.pairing.hand_over(copy);
        let exchange = Operation::new(
            DEVICE_ENTITY,
            "pair_exchange",
            "pair_exchange",
            [("copy".to_string(), name)].into(),
        );
        engine.execute_plan(vec![exchange], OpOrigin::User).await?;
        answered.await.context("the exchange gave no answer")
    }
}

#[async_trait]
impl JoinSteps for PairingSteps {
    type Staged = OwnerCopy;

    async fn copy(&self, invite: Secret<String>) -> anyhow::Result<OwnerCopy> {
        self.pairing.copy_from_owner(invite).await
    }

    async fn remove_staging(&self) -> anyhow::Result<()> {
        self.pairing.discard_copies()
    }

    async fn exchange(&self, copy: OwnerCopy) -> anyhow::Result<Value> {
        let exchanged = self.exchange_alone(copy).await;
        if let Err(why) = &exchanged {
            self.pairing
                .discard_copies()
                .with_context(|| format!("{why:#}; its copy is still on the disk"))?;
        }
        exchanged
    }
}

/// Serves the `device` operations of [`DevicePairing`] and those of the join.
pub struct DeviceJoinProvider {
    pairing: Arc<DevicePairing>,
    /// `None` in a session that syncs no files.
    files: Option<Arc<dyn FileSyncHold>>,
    net: JoinNet<PairingSteps>,
    /// The end of each join; its number is its place here.
    ends: Mutex<Vec<Shared<BoxFuture<'static, JoinEnd>>>>,
}

impl DeviceJoinProvider {
    pub fn start(
        pairing: Arc<DevicePairing>,
        engine: LateRef<BackendEngine>,
        files: Option<Arc<dyn FileSyncHold>>,
    ) -> Self {
        Self {
            net: JoinNet::start(PairingSteps {
                pairing: pairing.clone(),
                engine,
            }),
            pairing,
            files,
            ends: Default::default(),
        }
    }
}

#[async_trait]
impl DeviceJoinOperations<()> for DeviceJoinProvider {
    async fn pair_with_owner(&self, invite: Secret<String>) -> Result<OperationResult> {
        let end = self.net.join(invite)?.end().boxed().shared();
        let mut ends = self.ends.lock().unwrap();
        ends.push(end);
        let number = ends.len() as i64 - 1;
        Ok(OperationResult::declared_irreversible(
            vec![],
            "device.pair_with_owner: an adopted store cannot be un-adopted",
        )
        .with_response(Value::Integer(number)))
    }

    async fn pair_cancel_join(&self) -> Result<OperationResult> {
        self.net.cancel()?;
        Ok(OperationResult::declared_irreversible(
            vec![],
            "device.pair_cancel_join: an ended copy cannot go on",
        ))
    }
}

#[async_trait]
impl DeviceJoins for DeviceJoinProvider {
    async fn end(&self, number: i64) -> JoinEnd {
        let end = self.ends.lock().unwrap()[number as usize].clone();
        end.await
    }
}

#[async_trait]
impl OperationProvider for DeviceJoinProvider {
    fn operations(&self) -> Vec<OperationDescriptor> {
        let mut operations = self.pairing.operations();
        operations.extend(__operations_device_join_operations::device_join_operations(
            DEVICE_ENTITY,
            DEVICE_ENTITY,
            DEVICE_ENTITY,
            "id",
        ));
        operations
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> Result<OperationResult> {
        match op_name {
            "pair_with_owner" | "pair_cancel_join" => {
                __operations_device_join_operations::dispatch_operation::<_, ()>(
                    self, op_name, &params,
                )
                .await
            }
            // The exchange replaces the store that the offer would hand out.
            "pair_offer" if self.net.joining() => Err(
                "this device joins another device now; offer an invite after the end of the join"
                    .into(),
            ),
            _ => {
                // An ingest takes no claim, so the plan does not hold it back.
                let _held = match &self.files {
                    Some(files) if op_name == "pair_exchange" => Some(files.hold().await),
                    _ => None,
                };
                self.pairing
                    .execute_operation(entity_name, op_name, params)
                    .await
            }
        }
    }
}
