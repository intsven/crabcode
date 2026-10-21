//! The Unii tools: the agent's ways into the memory of its chat.
//!
//! `zoom` opens a line of the view into the two lines under it, and a message
//! whole; `date` gives a message's date; `search` finds the messages that
//! hold a text.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::session::unii;
use crate::tools::{
    get_integer_param, get_string_param, validate_required, ParameterSchema, ParameterType, Tool,
    ToolContext, ToolError, ToolHandler, ToolResult,
};

/// The tool id of the zoom tool.
pub const ZOOM: &str = "zoom";
/// The tool id of the date tool.
pub const DATE: &str = "date";
/// The tool id of the search tool.
pub const SEARCH: &str = "search";

/// The tools' kit: the memory of the session the tool call is in.
fn session_of(ctx: &ToolContext) -> Arc<unii::Session> {
    unii::service().session(&ctx.session_id)
}

/// Open the line `id+n` of the view into the two lines of `n/2` under it; `n`
/// = 1 gives the message whole.
pub struct ZoomTool;

impl ZoomTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolHandler for ZoomTool {
    fn definition(&self) -> Tool {
        Tool {
            id: ZOOM.to_string(),
            description: "Open the line id+n of the view into the two lines of n/2 under it; n = 1 (the default) gives the message whole. A long text comes in pages from character at, saying where to go on.".to_string(),
            parameters: vec![
                ParameterSchema {
                    name: "id".to_string(),
                    description: "The message id, or the line id to open".to_string(),
                    required: true,
                    param_type: ParameterType::Integer,
                },
                ParameterSchema {
                    name: "n".to_string(),
                    description: "How many messages the line covers, a power of 2".to_string(),
                    required: false,
                    param_type: ParameterType::Integer,
                },
                ParameterSchema {
                    name: "at".to_string(),
                    description: "The character to start a long text at".to_string(),
                    required: false,
                    param_type: ParameterType::Integer,
                },
            ],
            input_schema: None,
        }
    }

    fn validate(&self, params: &Value) -> Result<(), ToolError> {
        validate_required(params, &["id"])
    }

    async fn execute(&self, params: Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
        let id = get_integer_param(&params, "id").unwrap_or(0).max(0) as u64;
        let n = get_integer_param(&params, "n").unwrap_or(1).max(1) as u64;
        let at = get_integer_param(&params, "at").unwrap_or(0).max(0) as usize;
        let output = unii::zoom(&session_of(ctx), id, n, at);
        Ok(ToolResult::new("Zoom", output))
    }
}

/// The date and time of a message.
pub struct DateTool;

impl DateTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolHandler for DateTool {
    fn definition(&self) -> Tool {
        Tool {
            id: DATE.to_string(),
            description: "The date and time of message id.".to_string(),
            parameters: vec![ParameterSchema {
                name: "id".to_string(),
                description: "The message id".to_string(),
                required: true,
                param_type: ParameterType::Integer,
            }],
            input_schema: None,
        }
    }

    fn validate(&self, params: &Value) -> Result<(), ToolError> {
        validate_required(params, &["id"])
    }

    async fn execute(&self, params: Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
        let id = get_integer_param(&params, "id").unwrap_or(0).max(0) as u64;
        let output = unii::date(&session_of(ctx), id);
        Ok(ToolResult::new("Date", output))
    }
}

/// The original messages that hold a text.
pub struct SearchTool;

impl SearchTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolHandler for SearchTool {
    fn definition(&self) -> Tool {
        Tool {
            id: SEARCH.to_string(),
            description: "Find the original messages that contain text (plain text, any case), newest first, 20 at a time; before: id continues with older ones. zoom(id, 1) gives a hit whole.".to_string(),
            parameters: vec![
                ParameterSchema {
                    name: "text".to_string(),
                    description: "The text to look for".to_string(),
                    required: true,
                    param_type: ParameterType::String,
                },
                ParameterSchema {
                    name: "before".to_string(),
                    description: "Only messages before this id".to_string(),
                    required: false,
                    param_type: ParameterType::Integer,
                },
            ],
            input_schema: None,
        }
    }

    fn validate(&self, params: &Value) -> Result<(), ToolError> {
        validate_required(params, &["text"])?;
        let text = get_string_param(params, "text").unwrap_or_default();
        if text.trim().is_empty() {
            return Err(ToolError::Validation(
                "The text to look for cannot be empty".to_string(),
            ));
        }
        Ok(())
    }

    async fn execute(&self, params: Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
        if !unii::service().search_enabled() {
            return Ok(ToolResult::new(
                "Search",
                "The search tool is off: zoom is the way into the memory.".to_string(),
            ));
        }
        let text = get_string_param(&params, "text").unwrap_or_default();
        let before = get_integer_param(&params, "before").map(|value| value.max(0) as u64);
        let output = unii::search(&session_of(ctx), &text, before);
        Ok(ToolResult::new("Search", output))
    }
}
