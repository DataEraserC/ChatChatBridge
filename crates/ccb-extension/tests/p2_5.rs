use ccb_core::repository::{ApprovalAuditStore, StoreError};
use ccb_extension::approval::{
    ApprovalError, ApprovalStore, DEFAULT_APPROVAL_TTL_SECS, new_approval_handle_with_store,
};
use ccb_extension::bootstrap::BootstrapConfig;
use ccb_extension::bus::ActionBus;
use ccb_extension::journal::AuditJournal;
use ccb_extension::permission::PermissionService;
use ccb_extension::registry::ToolRegistry;
use ccb_extension::send::register_builtin_descriptors;
use ccb_proto::action::{Action, ActionStatus, TargetKind};
use ccb_proto::ids::{ActionId, ApprovalId, RequestId, RoomId, SenderId, TicketId};
use ccb_proto::permission::{
    ApprovalStatus, PermissionChars, PermissionRequest, PersistedApprovalState,
    PersistedJournalRecord, ToolClass, Verdict,
};
use ccb_proto::room::SenderRef;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct Backing {
    approvals: PersistedApprovalState,
    journal: Vec<PersistedJournalRecord>,
    fail_saves: bool,
}

#[derive(Default)]
struct FakeStore {
    backing: Mutex<Backing>,
}

impl FakeStore {
    fn bootstrapped(backing: Backing) -> Arc<dyn ApprovalAuditStore> {
        Arc::new(Self {
            backing: Mutex::new(backing),
        })
    }

    fn set_fail_saves(&self, fail: bool) {
        self.backing.lock().unwrap().fail_saves = fail;
    }
}

impl ApprovalAuditStore for FakeStore {
    fn load_approval_state(&self) -> Result<PersistedApprovalState, StoreError> {
        Ok(self.backing.lock().unwrap().approvals.clone())
    }

    fn save_approval_state(&self, state: &PersistedApprovalState) -> Result<(), StoreError> {
        let mut backing = self.backing.lock().unwrap();
        if backing.fail_saves {
            return Err(StoreError("injected approval save failure".into()));
        }
        backing.approvals = state.clone();
        Ok(())
    }

    fn load_journal_records(&self) -> Result<Vec<PersistedJournalRecord>, StoreError> {
        Ok(self.backing.lock().unwrap().journal.clone())
    }

    fn append_journal_record(&self, record: &PersistedJournalRecord) -> Result<(), StoreError> {
        let mut backing = self.backing.lock().unwrap();
        if backing.fail_saves {
            return Err(StoreError("injected journal save failure".into()));
        }
        if backing
            .journal
            .iter()
            .any(|existing| existing.audit.id == record.audit.id)
        {
            return Err(StoreError("duplicate journal id".into()));
        }
        backing.journal.push(record.clone());
        Ok(())
    }
}

fn sender(room: &str, sender: &str) -> SenderRef {
    SenderRef::new(RoomId::new(room), SenderId::new(sender))
}

fn request(id: &str) -> PermissionRequest {
    PermissionRequest {
        id: RequestId::new(id),
        action_id: ActionId::new("act-1"),
        requester: sender("P1", "u1"),
        effective_sender: sender("P1", "u1"),
        source_room_id: RoomId::new("P1"),
        tool: "qq:ban".into(),
        args: json!({"target": "x"}),
        class_a_f: ToolClass::A,
        permission_chars: PermissionChars::default(),
        actor_merged_room_id: None,
        targets: Vec::new(),
        bootstrap_admin: false,
    }
}

fn action_for(request: &PermissionRequest) -> Action {
    Action {
        id: request.action_id.clone(),
        action_type: request.tool.clone(),
        source_room_id: request.source_room_id.clone(),
        sender: request.requester.clone(),
        effective_sender: request.effective_sender.clone(),
        target_kind: TargetKind::Room,
        target_id: "P2".into(),
        args: request.args.clone(),
        permission_chars: request.permission_chars.clone(),
        status: ActionStatus::Pending,
    }
}

fn open_store(store: Arc<dyn ApprovalAuditStore>) -> ApprovalStore {
    ApprovalStore::with_store(store).unwrap()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn pending_approval_survives_restart_and_stays_one_shot() {
    let store = FakeStore::bootstrapped(Backing::default());
    let approver = sender("P2", "admin");
    let request = request("req-1");
    let action = action_for(&request);

    let (approval_id, ticket_id) = {
        let mut approvals = open_store(store.clone());
        approvals.record_denied(&request, &action).unwrap();
        let approval = approvals
            .create_approval(
                &request,
                &action,
                ApprovalStatus::Pending,
                approver.clone(),
                DEFAULT_APPROVAL_TTL_SECS,
                Instant::now(),
            )
            .unwrap();
        assert_eq!(approval.id, ApprovalId::new("approval-1"));
        assert_eq!(approval.ticket_id, TicketId::new("approval-ticket-1"));
        (approval.id, approval.ticket_id)
    };

    {
        let mut approvals = open_store(store.clone());
        assert_eq!(
            approvals
                .approval_by_ticket(&ticket_id)
                .expect("pending restored")
                .status,
            ApprovalStatus::Pending
        );
        let approved = approvals
            .approve_at_by_handle(ticket_id.as_str(), &approver, Instant::now())
            .expect("approve after restart");
        assert_eq!(approved.approval_id, approval_id);
        assert_eq!(approved.action.id, action.id);
        assert_eq!(approvals.take_ready().len(), 1);
    }

    {
        let mut approvals = open_store(store.clone());
        assert!(approvals.take_ready().is_empty());
        assert_eq!(
            approvals.approve_at_by_handle(ticket_id.as_str(), &approver, Instant::now()),
            Err(ApprovalError::AlreadyUsed)
        );
        approvals.record_denied(&request, &action).unwrap();
        let next = approvals
            .create_approval(
                &request,
                &action,
                ApprovalStatus::Pending,
                approver.clone(),
                DEFAULT_APPROVAL_TTL_SECS,
                Instant::now(),
            )
            .unwrap();
        assert_eq!(next.id, ApprovalId::new("approval-2"));
        assert_eq!(next.ticket_id, TicketId::new("approval-ticket-2"));
    }
}

#[test]
fn rejected_invalidated_and_expired_tickets_stay_terminal_after_restart() {
    let fake = Arc::new(FakeStore::default());
    let store: Arc<dyn ApprovalAuditStore> = fake.clone();
    let approver = sender("P2", "admin");
    let tickets = {
        let mut approvals = open_store(store.clone());
        let mut tickets = Vec::new();
        for index in 1..=3 {
            let request = request(&format!("req-{index}"));
            let action = action_for(&request);
            approvals.record_denied(&request, &action).unwrap();
            let approval = approvals
                .create_approval(
                    &request,
                    &action,
                    ApprovalStatus::Pending,
                    approver.clone(),
                    DEFAULT_APPROVAL_TTL_SECS,
                    Instant::now(),
                )
                .unwrap();
            tickets.push(approval.ticket_id);
        }
        approvals
            .reject_at_by_handle(tickets[0].as_str(), Instant::now())
            .unwrap();
        approvals
            .invalidate_approval(&ApprovalId::new("approval-2"))
            .unwrap();
        tickets
    };
    let (rejected_ticket, invalidated_ticket, expired_ticket) =
        (tickets[0].clone(), tickets[1].clone(), tickets[2].clone());
    {
        let mut backing = fake.backing.lock().unwrap();
        let record = backing
            .approvals
            .approvals
            .iter_mut()
            .find(|record| record.approval.ticket_id == expired_ticket)
            .unwrap();
        record.issued_at_unix_ms =
            now_unix_ms().saturating_sub(DEFAULT_APPROVAL_TTL_SECS * 1000 + 1000);
    }

    let mut approvals = open_store(store.clone());
    assert_eq!(
        approvals
            .approval(&ApprovalId::new("approval-3"))
            .unwrap()
            .status,
        ApprovalStatus::Expired
    );
    assert_eq!(
        approvals.approve_at_by_handle(rejected_ticket.as_str(), &approver, Instant::now()),
        Err(ApprovalError::Rejected)
    );
    assert_eq!(
        approvals.reject_at_by_handle(invalidated_ticket.as_str(), Instant::now()),
        Err(ApprovalError::Invalidated)
    );
    assert_eq!(
        approvals.approve_at_by_handle(expired_ticket.as_str(), &approver, Instant::now()),
        Err(ApprovalError::Expired)
    );
    drop(approvals);

    let mut reopened = open_store(store);
    assert_eq!(
        reopened.approve_at_by_handle(expired_ticket.as_str(), &approver, Instant::now()),
        Err(ApprovalError::Expired)
    );
}

#[test]
fn restored_snapshot_mismatch_invalidates_ticket() {
    let fake = Arc::new(FakeStore::default());
    let store: Arc<dyn ApprovalAuditStore> = fake.clone();
    let approver = sender("P2", "admin");
    let request = request("req-1");
    let action = action_for(&request);
    let ticket_id = {
        let mut approvals = open_store(store.clone());
        approvals.record_denied(&request, &action).unwrap();
        let approval = approvals
            .create_approval(
                &request,
                &action,
                ApprovalStatus::Pending,
                approver.clone(),
                DEFAULT_APPROVAL_TTL_SECS,
                Instant::now(),
            )
            .unwrap();
        approval.ticket_id
    };
    fake.backing.lock().unwrap().approvals.approvals[0]
        .action
        .args = json!({"target": "tampered"});

    let result = open_store(store.clone()).approve_at_by_handle(
        ticket_id.as_str(),
        &approver,
        Instant::now(),
    );
    assert_eq!(result, Err(ApprovalError::SnapshotMismatch));
    let reopened = open_store(store);
    assert_eq!(
        reopened.approval_by_ticket(&ticket_id).unwrap().status,
        ApprovalStatus::Invalidated
    );
}

#[test]
fn storage_failure_rolls_back_approval_mutation() {
    let fake = Arc::new(FakeStore::default());
    let store: Arc<dyn ApprovalAuditStore> = fake.clone();
    let approver = sender("P2", "admin");
    let request = request("req-1");
    let action = action_for(&request);
    let mut approvals = open_store(store.clone());
    approvals.record_denied(&request, &action).unwrap();
    let approval = approvals
        .create_approval(
            &request,
            &action,
            ApprovalStatus::Pending,
            approver.clone(),
            DEFAULT_APPROVAL_TTL_SECS,
            Instant::now(),
        )
        .unwrap();

    fake.set_fail_saves(true);
    let error = approvals
        .approve_at_by_handle(approval.ticket_id.as_str(), &approver, Instant::now())
        .unwrap_err();
    assert!(matches!(error, ApprovalError::Storage(_)));
    assert_eq!(
        approvals.approval(&approval.id).unwrap().status,
        ApprovalStatus::Pending
    );
    assert!(!approvals.record(&approval.id).unwrap().consumed);
    assert!(approvals.take_ready().is_empty());

    let create_error = approvals
        .create_approval(
            &request,
            &action,
            ApprovalStatus::Pending,
            approver.clone(),
            DEFAULT_APPROVAL_TTL_SECS,
            Instant::now(),
        )
        .unwrap_err();
    assert!(matches!(create_error, ApprovalError::Storage(_)));
    assert_eq!(approvals.approvals().len(), 1);

    fake.set_fail_saves(false);
    let approved = approvals
        .approve_at_by_handle(approval.ticket_id.as_str(), &approver, Instant::now())
        .unwrap();
    assert_eq!(approved.approval_id, approval.id);
}

#[test]
fn audit_journal_persists_and_continues_ids_after_restart() {
    let store = FakeStore::bootstrapped(Backing::default());
    {
        let mut journal = AuditJournal::with_store(store.clone()).unwrap();
        let first = journal
            .record(request("req-1"), Verdict::Deny, "policy deny")
            .unwrap();
        assert_eq!(first.id.as_str(), "audit-1");
        let second = journal
            .record(request("req-2"), Verdict::Allow, "wide mode")
            .unwrap();
        assert_eq!(second.id.as_str(), "audit-2");
    }
    {
        let mut journal = AuditJournal::with_store(store.clone()).unwrap();
        assert_eq!(journal.len(), 2);
        assert_eq!(journal.records()[0].audit.id.as_str(), "audit-1");
        assert_eq!(journal.records()[1].request.id.as_str(), "req-2");
        let third = journal
            .record(request("req-3"), Verdict::Allow, "after restart")
            .unwrap();
        assert_eq!(third.id.as_str(), "audit-3");
    }
    let reopened = AuditJournal::with_store(store).unwrap();
    assert_eq!(reopened.len(), 3);
    assert_eq!(
        reopened
            .records()
            .iter()
            .map(|record| record.audit.id.as_str())
            .collect::<Vec<_>>(),
        vec!["audit-1", "audit-2", "audit-3"]
    );
}

#[test]
fn restarted_system_resumes_request_ids_from_persisted_records() {
    let store = FakeStore::bootstrapped(Backing::default());
    {
        let mut approvals = open_store(store.clone());
        let request = request("req-7");
        let action = action_for(&request);
        approvals.record_denied(&request, &action).unwrap();
    }
    {
        let mut journal = AuditJournal::with_store(store.clone()).unwrap();
        journal
            .record(request("req-9"), Verdict::Allow, "earlier allow")
            .unwrap();
    }

    let bootstrap = BootstrapConfig::from_toml_str("[permission]\nmode = \"wide\"").unwrap();
    let mut permissions = PermissionService::from_bootstrap(&bootstrap);
    permissions.set_journal(AuditJournal::with_store(store.clone()).unwrap());
    let approvals = new_approval_handle_with_store(store.clone()).unwrap();
    let mut registry = ToolRegistry::new();
    register_builtin_descriptors(&mut registry).unwrap();
    let mut bus = ActionBus::with_approvals(registry, permissions, approvals);

    let request = request("ignored");
    let mut action = action_for(&request);
    action.id = ActionId::new("act-new");
    action.action_type = "ccb:send".into();
    bus.authorize(&action).unwrap();
    let journal = bus.permissions().journal();
    let records = journal.records();
    assert_eq!(records.last().unwrap().request.id.as_str(), "req-10");
}
