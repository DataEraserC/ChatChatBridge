use crate::bus::{ActionBus, ActionResult};
use crate::dispatch::{self, DispatchBook};
use crate::send::{self, CCB_DISPATCH, CCB_DISPATCH_RETRY, CCB_SEND};
use ccb_core::bridge::Bridge;
use ccb_core::repository::Repository;
use ccb_proto::action::Action;
use std::time::Instant;

/// 把底座 Bridge、ActionBus 与 dispatch 状态接到一起的执行入口。
pub struct Runtime<R: Repository> {
    bridge: Bridge<R>,
    bus: ActionBus,
    dispatches: DispatchBook,
}

impl<R: Repository> Runtime<R> {
    pub fn new(bridge: Bridge<R>, bus: ActionBus) -> Self {
        Self {
            bridge,
            bus,
            dispatches: DispatchBook::new(),
        }
    }

    pub fn bridge(&self) -> &Bridge<R> {
        &self.bridge
    }

    pub fn bridge_mut(&mut self) -> &mut Bridge<R> {
        &mut self.bridge
    }

    pub fn bus(&self) -> &ActionBus {
        &self.bus
    }

    pub fn bus_mut(&mut self) -> &mut ActionBus {
        &mut self.bus
    }

    pub fn dispatches(&self) -> &DispatchBook {
        &self.dispatches
    }

    pub fn call_tool(&mut self, action: Action) -> ActionResult {
        self.call_tool_at(action, Instant::now())
    }

    /// `now` 显式传入，便于确定性测试重试票据 TTL。
    pub fn call_tool_at(&mut self, action: Action, now: Instant) -> ActionResult {
        if let Err(result) = self.bus.authorize(&action) {
            return result;
        }
        match action.action_type.as_str() {
            CCB_SEND => send::execute_send(&mut self.bridge, &action),
            CCB_DISPATCH => dispatch::execute_dispatch(
                &mut self.bridge,
                &mut self.bus,
                &mut self.dispatches,
                &action,
                now,
            ),
            CCB_DISPATCH_RETRY => dispatch::execute_dispatch_retry(
                &mut self.bridge,
                &self.bus,
                &mut self.dispatches,
                &action,
                now,
            ),
            _ => self.bus.execute_authorized(&action),
        }
    }
}
