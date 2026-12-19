use crate::approval::parse_sequence_suffix;
use ccb_core::repository::{ApprovalAuditStore, StoreError};
use ccb_proto::ids::{AuditEntryId, RequestId};
use ccb_proto::permission::{AuditEntry, PermissionRequest, PersistedJournalRecord, Verdict};
use std::sync::Arc;

pub type JournalRecord = PersistedJournalRecord;

/// action journal：所有判定（含普通工具调用）都记录，不只打 stderr。
#[derive(Default)]
pub struct AuditJournal {
    records: Vec<JournalRecord>,
    next_seq: u64,
    store: Option<Arc<dyn ApprovalAuditStore>>,
}

impl AuditJournal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_store(store: Arc<dyn ApprovalAuditStore>) -> Result<Self, StoreError> {
        let records = store.load_journal_records()?;
        let next_seq = records
            .iter()
            .filter_map(|record| parse_sequence_suffix(record.audit.id.as_str(), "audit-"))
            .max()
            .unwrap_or(0)
            .max(records.len() as u64);
        Ok(Self {
            records,
            next_seq,
            store: Some(store),
        })
    }

    pub fn record(
        &mut self,
        request: PermissionRequest,
        verdict: Verdict,
        reason: impl Into<String>,
    ) -> Result<AuditEntry, StoreError> {
        let next_seq = self.next_seq + 1;
        let audit = AuditEntry {
            id: AuditEntryId::new(format!("audit-{next_seq}")),
            request_id: request.id.clone(),
            verdict,
            reason: reason.into(),
        };
        let record = JournalRecord {
            request,
            audit: audit.clone(),
        };
        if let Some(store) = &self.store {
            store.append_journal_record(&record)?;
        }
        self.next_seq = next_seq;
        self.records.push(record);
        Ok(audit)
    }

    pub fn records(&self) -> &[JournalRecord] {
        &self.records
    }

    pub fn entries(&self) -> impl Iterator<Item = &AuditEntry> {
        self.records.iter().map(|record| &record.audit)
    }

    pub fn for_request(&self, request_id: &RequestId) -> Option<&JournalRecord> {
        self.records
            .iter()
            .find(|record| &record.request.id == request_id)
    }

    pub fn max_request_seq(&self) -> u64 {
        self.records
            .iter()
            .filter_map(|record| parse_sequence_suffix(record.request.id.as_str(), "req-"))
            .max()
            .unwrap_or(0)
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}
