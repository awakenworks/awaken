// @formal surface requirement=runtime.capabilities.capability_floor
// @formal reason: Static owner: NamespaceSandbox's implementation of the admitted Sandbox contract.
// @formal reason: Dynamic path: spawn, mount, Artifact access, status, and disposal revalidate the exact
// @formal reason: root and realization evidence, with destructive cleanup requiring the
// @formal reason: aggregate-projected effect fence; it creates no parallel Sandbox authority and is not a
// @formal reason: direct formal-proof claim.
use super::*;

#[async_trait]
impl pc::Sandbox for NamespaceSandbox {
    async fn dispose_unattached(&self) -> Result<(), pc::SandboxError> {
        self.dispose().await
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn handle(&self) -> pc::SandboxHandle {
        if let Some(handle) = &self.adopted_handle {
            return handle.clone();
        }
        let previous = crate::NamespaceSandboxHandleV1 {
            outputs_path: self.outputs_path.clone(),
            base_env: self.base_env.clone(),
            network: self.network.clone(),
            control_services: self.control_services.clone(),
        };
        match self.realization.current() {
            Some(realization) => pc::SandboxHandle::namespace_v2(
                NamespaceProvider::provider_kind(),
                &self.id,
                crate::NamespaceSandboxHandleV2 {
                    previous,
                    realization_fingerprint: realization.fingerprint().clone(),
                    effect_fence: realization.effect_fence().clone(),
                    physical_incarnation: realization.physical_incarnation().to_owned(),
                    owned_paths: self.owned_paths.lock().clone(),
                },
            )
            .with_memory_materializations(self.memory_materializations.lock().clone())
            .expect("Namespace sandbox cached canonical Memory materialization evidence"),
            // Preserve decode-only V1 compatibility without inventing current
            // provider realization or Repository ownership evidence.
            None => {
                pc::SandboxHandle::namespace(NamespaceProvider::provider_kind(), &self.id, previous)
            }
        }
    }

    async fn spawn(
        &self,
        command: pc::Command,
    ) -> Result<Box<dyn pc::ProcessHandle>, pc::SandboxError> {
        self.require_root_identity()?;
        #[cfg(target_os = "linux")]
        let mut execution_guard = self.begin_tracked_execution()?;
        let stdio = command.stdio;
        let command = self.materialize_command(command).await?;
        #[cfg(target_os = "linux")]
        let with_pre_go_gate = execution_guard.is_some();
        #[cfg(not(target_os = "linux"))]
        let with_pre_go_gate = false;
        let (mut cmd, launch_info) = self.process_command(&command, with_pre_go_gate)?;
        let (out, e) = match stdio {
            pc::Stdio::Inherit => (ProcStdio::inherit(), ProcStdio::inherit()),
            pc::Stdio::Piped => (ProcStdio::piped(), ProcStdio::piped()),
            pc::Stdio::Null => (ProcStdio::null(), ProcStdio::null()),
        };
        cmd.stdout(out).stderr(e);
        let pending = launch_info.spawn(&mut cmd, "spawn")?;
        drop(cmd);
        #[cfg(target_os = "linux")]
        let process = if let Some(guard) = execution_guard.as_mut() {
            pending
                .bind_with_pre_go_record(|identity| {
                    guard.record_execution(identity)?;
                    self.track_owned_execution(identity);
                    Ok(())
                })
                .await?
        } else {
            pending.bind().await?
        };
        #[cfg(not(target_os = "linux"))]
        let process = pending.bind().await?;
        Ok(Box::new(process))
    }

    async fn attach(
        &self,
        req: pc::MountRequirement,
    ) -> Result<pc::RealizedMount, pc::SandboxError> {
        let root_identity = self.require_root_identity()?;
        // Dynamic mount decision table:
        // Inline bytes + RO/RW -> materialize and add one bind;
        // any source requiring an external resolver -> reject without layout change.
        pc::validate_mount_requirements(
            std::slice::from_ref(&req),
            &NamespaceProvider::capabilities(),
        )
        .map_err(pc::SandboxError::from)?;
        let mut memory_mounts = self.memory_mounts.lock().await;
        memory_mounts
            .release_unconfirmed(|| self.require_root_identity().map(|_| ()))
            .await?;
        let (destination_exists, live_memory_exists) = {
            let layout = self.layout.read().map_err(layout_poisoned)?;
            (
                layout.iter().any(|mount| mount.dest == req.mount_path),
                layout.iter().any(|mount| {
                    mount.dest == req.mount_path
                        && mount.boundary == RenderMountBoundary::ManagedMemoryStore
                }),
            )
        };
        let recovered_copy_exists = self
            .memory_materializations
            .lock()
            .iter()
            .any(|evidence| evidence.mount_path == req.mount_path);
        if live_memory_exists
            || recovered_copy_exists
            || (destination_exists && matches!(req.source, pc::MountSource::MemoryStore { .. }))
        {
            return Err(pc::SandboxError::conflict(
                "runtime Memory attachment cannot replace an existing mount participant",
            ));
        }
        let host = host_projection_path(&self.root, &self.host_workspace, &req.mount_path)?;
        let memory =
            crate::mount_memory_requirement(&self.memory_mounter, &req, &host, &mut memory_mounts)
                .await?;
        self.require_root_identity()?;
        if let Some((realized, materialization)) = memory {
            let rendered = RenderMount {
                host: host.clone(),
                dest: req.mount_path.clone(),
                read_only: req.access == pc::MountAccess::ReadOnly,
                boundary: RenderMountBoundary::ManagedMemoryStore,
            };
            // Publish the guard and its evidence under the same lock order used
            // by reconciliation acknowledgement, so no snapshot can drain an
            // unrepresented Copy participant.
            let mut memory_materializations = self.memory_materializations.lock();
            let mut layout = self.layout.write().map_err(layout_poisoned)?;
            layout.retain(|mount| mount.dest != req.mount_path);
            layout.push(rendered);
            if let Some(materialization) = materialization {
                memory_materializations.push(materialization);
            }
            memory_mounts.confirm(&req, &host);
            return Ok(realized);
        }
        let (contents, content_hash) = match &req.source {
            pc::MountSource::Inline { contents } => (contents.as_bytes(), None),
            pc::MountSource::InlineBytes {
                contents,
                content_hash,
            } => (contents.as_slice(), content_hash.clone()),
            _ => {
                return Err(pc::SandboxError::unsupported(format!(
                    "runtime attach for mount {:?} requires a provider-owned resolver",
                    req.mount_id
                )));
            }
        };
        verify(&req.source, contents)?;
        let relative = host.strip_prefix(self.root.root()).map_err(|_| {
            pc::SandboxError::invalid("namespace attachment path escaped its sandbox root")
        })?;
        awaken_fs_durability::write_relative_file_atomic(
            self.root.root(),
            root_identity,
            relative,
            contents,
            0o600,
        )
        .map_err(|error| pc::SandboxError::backend("attach", error))?;
        let mut layout = self.layout.write().map_err(layout_poisoned)?;
        layout.retain(|mount| mount.dest != req.mount_path);
        layout.push(RenderMount {
            host,
            dest: req.mount_path.clone(),
            read_only: req.access == pc::MountAccess::ReadOnly,
            boundary: RenderMountBoundary::General,
        });
        Ok(pc::RealizedMount {
            mount_id: req.mount_id,
            mount_path: req.mount_path,
            access: req.access,
            realization: pc::Realization::Bind,
            content_hash,
        })
    }

    async fn artifacts(&self) -> Result<Vec<pc::Artifact>, pc::SandboxError> {
        let Some(identity) = self.root_identity_for_access()? else {
            return Ok(Vec::new());
        };
        Ok(
            crate::artifacts::scan_outputs(&self.root, identity, &self.outputs_path)?
                .into_iter()
                .map(|(artifact, _)| artifact)
                .collect(),
        )
    }

    async fn read_artifact(&self, id: &str) -> Result<Vec<u8>, pc::SandboxError> {
        let Some(identity) = self.root_identity_for_access()? else {
            return Err(pc::SandboxError::not_found(format!(
                "no artifact with id {id:?}"
            )));
        };
        for (artifact, bytes) in
            crate::artifacts::scan_outputs(&self.root, identity, &self.outputs_path)?
        {
            if artifact.id == id {
                return Ok(bytes);
            }
        }
        Err(pc::SandboxError::not_found(format!(
            "no artifact with id {id:?}"
        )))
    }

    fn realized(&self) -> &[pc::RealizedMount] {
        &self.realized
    }

    async fn process(
        &self,
        _process_id: &str,
    ) -> Result<Box<dyn pc::ProcessHandle>, pc::SandboxError> {
        Err(pc::SandboxError::unsupported(
            "local namespace tier cannot reattach to a process across owners",
        ))
    }

    async fn status(&self) -> Result<pc::SandboxStatus, pc::SandboxError> {
        Ok(if self.root_identity_for_access()?.is_some() {
            pc::SandboxStatus::Ready
        } else {
            pc::SandboxStatus::Terminated
        })
    }

    async fn renew_lease(&self) -> Result<(), pc::SandboxError> {
        Ok(())
    }

    async fn acknowledge_memory_reconciliation(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        complete_materializations: &[pc::MemoryMaterializationEvidence],
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        crate::acknowledge_memory_reconciliation(
            &self.memory_reconciliation_ack,
            &self.memory_mounts,
            effect_fence,
            authority,
            complete_materializations,
            || {
                let handle = pc::Sandbox::handle(self);
                Ok(handle
                    .memory_materializations()?
                    .unwrap_or_default()
                    .to_vec())
            },
            |admitted| {
                crate::authorize_terminal_disposal(
                    &self.realization_root,
                    &self.realization,
                    &self.terminal_removal,
                    effect_fence,
                    admitted,
                )
                .map(|_| ())
            },
        )
        .await
    }

    async fn prepare_disposal_for_effect(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<pc::SandboxEffectFence, pc::SandboxError> {
        let handle = pc::Sandbox::handle(self);
        let complete_materializations = handle.memory_materializations()?.unwrap_or_default();
        crate::prepare_terminal_disposal(
            &self.memory_reconciliation_ack,
            complete_materializations,
            &self.realization_root,
            &self.realization,
            &self.terminal_removal,
            effect_fence,
            authority,
        )
    }

    async fn dispose_for_effect(
        &self,
        authorization: &pc::SandboxDisposalAuthorization,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        crate::dispose_terminal_realization(
            &self.memory_mounts,
            &self.realization_root,
            &self.secret_paths,
            &self.terminal_removal,
            authorization,
            authority,
            self.control_publication.close_for_dispose(),
        )
        .await
    }
}

impl NamespaceSandbox {
    // Relocated from the Sandbox/SandboxProvider trait: the unfenced ports
    // are no longer a trait obligation or a reachable escape hatch. They stay
    // as this type's own implementation detail, used by its fenced edges.
    pub async fn dispose(&self) -> Result<(), pc::SandboxError> {
        if self.realization.current().is_some() {
            return Err(pc::SandboxError::fence_rejected(
                "current durable sandbox disposal requires an aggregate effect fence",
            ));
        }
        self.control_publication.close_for_dispose().await;
        self.release_memory_mounts().await?;
        self.shred_secrets()?;
        crate::realization_marker::dispose_legacy(
            self.root.root(),
            self.realization.legacy_live_identity(),
        )
    }
}
