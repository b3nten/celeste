use super::*;
use celeste_core::ModelSpec;
use std::collections::HashSet;

/// A role, not a running conversation. Missing overrides inherit at spawn time.
#[derive(Clone)]
pub struct Subagent {
    pub name: String,
    pub description: String,
    pub prompt: String,
    pub model: Option<Arc<dyn Model>>,
    pub reasoning: Option<Reasoning>,
    /// An allowlist of parent tools. `Some(vec![])` grants no tools.
    pub tools: Option<Vec<String>>,
}

impl Subagent {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            prompt: String::new(),
            model: None,
            reasoning: None,
            tools: None,
        }
    }
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = prompt.into();
        self
    }
    pub fn model(mut self, model: Arc<dyn Model>) -> Self {
        self.model = Some(model);
        self
    }
    pub fn reasoning(mut self, level: Reasoning) -> Self {
        self.reasoning = Some(level);
        self
    }
    pub fn tools(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = Some(names.into_iter().map(Into::into).collect());
        self
    }

    fn resolve_reasoning(
        &self,
        spec: &ModelSpec,
        inherited: Option<Reasoning>,
    ) -> Result<Option<Reasoning>, String> {
        let supported = |level: &Reasoning| match level {
            Reasoning::Off | Reasoning::Budget(0) => true,
            _ if spec.reasoning == Some(false) => false,
            Reasoning::Budget(_) => true,
            _ => {
                spec.reasoning_efforts.is_empty()
                    || spec
                        .reasoning_efforts
                        .iter()
                        .any(|effort| Reasoning::parse(effort).ok().as_ref() == Some(level))
            }
        };
        match self.reasoning {
            Some(level) if !supported(&level) => Err(format!(
                "subagent {:?}: model {}:{} does not support reasoning level {level}",
                self.name, spec.provider, spec.name
            )),
            Some(level) => Ok(Some(level)),
            None => Ok(inherited.filter(supported)),
        }
    }

    pub(super) fn configure(&self, agent: &mut Agent) -> Result<(), String> {
        if let Some(model) = &self.model {
            agent.model = model.clone();
        }
        let spec = agent.model.spec();
        agent.request.reasoning = self.resolve_reasoning(spec, agent.request.reasoning)?;
        agent.request.system = Some(if let Some(factory) = agent.subagent_context.take() {
            let (prompt, context) = factory.create(&self.prompt, spec);
            agent.context = Some(context);
            prompt
        } else {
            self.prompt.clone()
        });
        Ok(())
    }
}

/// Build each child's role prompt and independent source of changing facts.
pub trait SubagentContext: Send + Sync {
    fn create(&self, prompt: &str, model: &ModelSpec) -> (String, Arc<dyn ContextSource>);
}

pub(super) fn validate(agent: &Agent) -> Result<(), String> {
    if agent.worker_tools
        && agent
            .tools
            .specs()
            .iter()
            .any(|spec| delegation::worker_tool(&spec.name) || spec.name == "ask_parent")
    {
        return Err("reserved worker tool name".into());
    }
    if agent.subagents.is_empty() {
        return Ok(());
    }
    if agent.worker_tools && (agent.subagents.len() != 1 || agent.subagents[0].model.is_none()) {
        return Err("worker tools require a single role with an explicit model".into());
    }
    if agent.max_subagents == 0 {
        return Err("subagent concurrency must be positive".into());
    }
    let tools = agent.tools.specs();
    let mut names = HashSet::new();
    for definition in agent.subagents.iter() {
        if !names.insert(&definition.name) {
            return Err(format!("duplicate subagent {:?}", definition.name));
        }
        definition.validate(&tools)?;
    }
    Ok(())
}

impl Subagent {
    /// Check a definition independently so one bad file need not disable other roles.
    pub fn validate(&self, tools: &[celeste_core::ToolSpec]) -> Result<(), String> {
        if let Some(tool) = tools.iter().find(|tool| delegation::reserved(&tool.name)) {
            return Err(format!("reserved delegation tool {:?}", tool.name));
        }
        let name = &self.name;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err(format!("invalid subagent name {name:?}"));
        }
        if self.description.trim().is_empty() || self.prompt.trim().is_empty() {
            return Err(format!("subagent {name:?} needs a description and prompt"));
        }
        // An inherited model may change before spawn. Only a pinned model
        // can make a definition incompatible at configuration time.
        if let Some(model) = &self.model {
            self.resolve_reasoning(model.spec(), None)?;
        }
        for tool in self.tools.iter().flatten() {
            if !tools.iter().any(|spec| spec.name == *tool) {
                return Err(format!("subagent {name:?}: parent has no tool {tool:?}"));
            }
        }
        Ok(())
    }
}
