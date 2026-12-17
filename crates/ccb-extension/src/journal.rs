use ccb_proto::ids::{AuditEntryId, RequestId};
use ccb_proto::permission::{AuditEntry, PermissionRequest, Verdict};

#[derive(Debug, Clone, PartialEq)]
pub struct JournalRecord {
    pub request: PermissionRequest,
    pub audit: AuditEntry,
}

/// action journal：所有判定（含普通工具调用）都记录，不只打 stderr。
#[derive(Debug, Default)]
pub struct AuditJournal {
    records: Vec<JournalRecord>,
    next_seq: u64,
}

impl AuditJournal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &mut self,
        request: PermissionRequest,
        verdict: Verdict,
        reason: impl Into<String>,
    ) -> AuditEntry {
        self.next_seq += 1;
        let audit = AuditEntry {
            id: AuditEntryId::new(format!("audit-{}", self.next_seq)),
            request_id: request.id.clone(),
            verdict,
            reason: reason.into(),
        };
        self.records.push(JournalRecord {
            request,
            audit: audit.clone(),
        });
        audit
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

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}
