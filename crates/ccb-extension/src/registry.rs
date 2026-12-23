use ccb_core::error::CoreError;
use ccb_proto::action::Action;
use ccb_proto::error::{ContractViolation, ErrorCode};
use ccb_proto::tool::ToolDescriptor;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

pub trait ToolExecutor: Send + Sync {
    fn execute(&self, action: &Action) -> Result<Value, CoreError>;
}

pub struct ToolFn<F>(pub F);

impl<F> ToolExecutor for ToolFn<F>
where
    F: Fn(&Action) -> Result<Value, CoreError> + Send + Sync + 'static,
{
    fn execute(&self, action: &Action) -> Result<Value, CoreError> {
        (self.0)(action)
    }
}

/// 单一 Tool Registry：描述符与执行器同表登记。
#[derive(Default, Clone)]
pub struct ToolRegistry {
    descriptors: BTreeMap<String, ToolDescriptor>,
    executors: BTreeMap<String, Arc<dyn ToolExecutor>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        descriptor: ToolDescriptor,
        executor: Box<dyn ToolExecutor>,
    ) -> Result<(), ContractViolation> {
        let name = descriptor.name.clone();
        self.register_descriptor(descriptor)?;
        self.executors.insert(name, Arc::from(executor));
        Ok(())
    }

    /// 只登记描述符（内置工具由上层执行，不放进 executors）。
    pub fn register_descriptor(
        &mut self,
        descriptor: ToolDescriptor,
    ) -> Result<(), ContractViolation> {
        descriptor.validate()?;
        if self.descriptors.contains_key(&descriptor.name) {
            return Err(ContractViolation(format!(
                "duplicate tool registration: {}",
                descriptor.name
            )));
        }
        self.descriptors.insert(descriptor.name.clone(), descriptor);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&ToolDescriptor> {
        self.descriptors.get(name)
    }

    pub fn descriptors(&self) -> impl Iterator<Item = &ToolDescriptor> {
        self.descriptors.values()
    }

    pub fn execute(&self, action: &Action) -> Result<Value, CoreError> {
        let Some(executor) = self.executors.get(&action.action_type) else {
            return Err(CoreError::new(
                ErrorCode::NotFound,
                format!("unknown tool {}", action.action_type),
            ));
        };
        executor.execute(action)
    }
}
