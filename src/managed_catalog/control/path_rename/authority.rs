use super::*;

fn writer_key(intent: &NodeRenameVolumeIntent) -> Result<Vec<u8>> {
    let namespace = record_id(&intent.record.namespace)?;
    Ok([
        PREFIX,
        b"rename-issued/1/",
        namespace.as_bytes(),
        intent.volume().as_bytes(),
        intent.id().as_bytes(),
    ]
    .concat())
}

pub(super) async fn writer_at(
    tr: &Transaction,
    intent: &NodeRenameVolumeIntent,
) -> Result<Option<u64>> {
    tr.get(&writer_key(intent)?, false)
        .await?
        .map(|raw| {
            if raw.len() != 8 || !volume_write_binding::is_drive_epoch(read_u64(&raw)) {
                return Err(CatalogError::Corrupt("rename 逐卷写驱代次损坏"));
            }
            Ok(read_u64(&raw))
        })
        .transpose()
}

pub(super) async fn authorize(
    tr: &Transaction,
    route: ActiveLibraryRoute,
    owner: u64,
    intent: &NodeRenameVolumeIntent,
) -> Result<Uuid> {
    node_attempts::media_namespace(tr, &intent.record.library, route, owner, intent.volume()).await
}

pub(super) async fn bind_writer(
    tr: &Transaction,
    intent: &NodeRenameVolumeIntent,
    owner: u64,
) -> Result<()> {
    match writer_at(tr, intent).await? {
        Some(previous) if previous != owner => Err(CatalogError::OwnerFenced),
        Some(_) => Ok(()),
        None => {
            let key = writer_key(intent)?;
            tr.set(&key, &owner.to_be_bytes());
            Ok(())
        }
    }
}

impl ManagedCatalog {
    pub(crate) async fn can_resume_node_rename_intent(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        intent: &NodeRenameVolumeIntent,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        authorize(&tr, route, owner, intent).await?;
        if !volume_write_binding::is_drive_epoch(owner) {
            return Ok(intent.original_owner_epoch() == owner);
        }
        Ok(writer_at(&tr, intent)
            .await?
            .is_none_or(|previous| previous == owner))
    }
}
