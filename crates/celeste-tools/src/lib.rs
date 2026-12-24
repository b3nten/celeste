mod args;
mod bash;
mod edit;
mod fuzzy;
mod read;
mod text;
pub mod web;
mod workspace;
mod write;

pub use bash::Bash;
pub use celeste_sandbox::Sandbox;
pub use edit::Edit;
pub use read::Read;
pub use workspace::{Workspace, file_scope};
pub use write::Write;

use celeste_core::{ToolError, Toolbox};
use serde_json::{Value, json};

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

pub fn files(workspace: Workspace) -> Result<Toolbox, ToolError> {
    Toolbox::new()
        .with(Read::new(workspace.clone()))?
        .with(Write::new(workspace.clone()))?
        .with(Edit::new(workspace))
}

pub fn scoped_files(workspace: Workspace, external: bool) -> Result<Toolbox, ToolError> {
    files(workspace.scoped(external))
}

pub fn scoped_coding(workspace: Workspace) -> Result<Toolbox, ToolError> {
    coding(workspace.scoped(false))
}

pub fn coding(workspace: Workspace) -> Result<Toolbox, ToolError> {
    let unavailable = |error: std::io::Error| {
        ToolError::failed_with(
            celeste_core::FailureKind::SandboxUnavailable,
            error.to_string(),
        )
    };
    let sandbox = Sandbox::new(workspace.path()).map_err(unavailable)?;
    #[cfg(unix)]
    if !workspace
        .matches_root(&sandbox.root_metadata().map_err(unavailable)?)
        .map_err(unavailable)?
    {
        return Err(ToolError::Denied("workspace root was replaced".into()));
    }
    files(workspace)?.with(Bash::new(sandbox))
}
