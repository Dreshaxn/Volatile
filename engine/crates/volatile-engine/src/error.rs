/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! Errors that cross the process boundary, and cooperative cancellation.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Stable codes that the IDE turns into messages and recovery actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    Internal,
    Cancelled,
    NotOpen,
    UnknownFile,
    UnknownSymbol,
    UnsupportedVersion,
    ScopeTooLarge,
}

impl ErrorCode {
    pub fn number(self) -> i64 {
        match self {
            Self::ParseError => -32700,
            Self::InvalidRequest => -32600,
            Self::MethodNotFound => -32601,
            Self::InvalidParams => -32602,
            Self::Internal => -32603,
            // Matches the code that the Language Server Protocol uses.
            Self::Cancelled => -32800,
            Self::NotOpen => 1,
            Self::UnknownFile => 2,
            Self::UnknownSymbol => 3,
            Self::UnsupportedVersion => 4,
            Self::ScopeTooLarge => 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    pub code: ErrorCode,
    pub message: String,
}

impl EngineError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for EngineError {}

pub type EngineResult<T> = Result<T, EngineError>;

/// A flag that the reader thread sets while a worker is still computing.
#[derive(Debug, Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Long loops call this between units of work.
    pub fn check(&self) -> EngineResult<()> {
        if self.0.load(Ordering::Relaxed) {
            return Err(EngineError::new(
                ErrorCode::Cancelled,
                "The request was cancelled",
            ));
        }
        Ok(())
    }
}
