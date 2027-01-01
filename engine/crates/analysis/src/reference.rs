use std::error::Error;
use std::fmt;
use std::path::{Component, PathBuf};

use crate::{FileAnalysis, Symbol};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReference {
    pub relative_path: PathBuf,
    pub symbol_name: Option<String>,
}

impl SourceReference {
    pub fn parse(value: &str) -> Result<Self, ReferenceParseError> {
        let value = value
            .strip_prefix('@')
            .ok_or(ReferenceParseError::MissingAtPrefix)?;
        let (path, symbol_name) = match value.split_once(':') {
            Some((path, symbol)) if !symbol.is_empty() => (path, Some(symbol.to_owned())),
            Some(_) => return Err(ReferenceParseError::EmptySymbol),
            None => (value, None),
        };
        let relative_path = PathBuf::from(path);
        let path_is_valid = !relative_path.as_os_str().is_empty()
            && !relative_path.is_absolute()
            && relative_path
                .extension()
                .and_then(|extension| extension.to_str())
                == Some("py")
            && relative_path
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
        if !path_is_valid {
            return Err(ReferenceParseError::InvalidPath(relative_path));
        }
        let relative_path = relative_path
            .components()
            .filter_map(|component| match component {
                Component::Normal(value) => Some(value),
                _ => None,
            })
            .collect();

        Ok(Self {
            relative_path,
            symbol_name,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceParseError {
    MissingAtPrefix,
    EmptySymbol,
    InvalidPath(PathBuf),
}

impl fmt::Display for ReferenceParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingAtPrefix => formatter.write_str("source references must start with '@'"),
            Self::EmptySymbol => formatter.write_str("the symbol name after ':' cannot be empty"),
            Self::InvalidPath(path) => write!(
                formatter,
                "source references require a project-relative Python path: {}",
                path.display()
            ),
        }
    }
}

impl Error for ReferenceParseError {}

#[derive(Debug, PartialEq, Eq)]
pub enum SymbolSelection<'analysis> {
    File(&'analysis [Symbol]),
    Symbol(&'analysis Symbol),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolSelectionError {
    FileMismatch {
        requested: PathBuf,
        analyzed: PathBuf,
    },
    NotFound {
        name: String,
    },
    Ambiguous {
        name: String,
        candidates: Vec<String>,
    },
}

impl fmt::Display for SymbolSelectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileMismatch {
                requested,
                analyzed,
            } => write!(
                formatter,
                "reference targets {}, but analysis is for {}",
                requested.display(),
                analyzed.display()
            ),
            Self::NotFound { name } => write!(formatter, "symbol '{name}' was not found"),
            Self::Ambiguous { name, candidates } => write!(
                formatter,
                "symbol '{name}' is ambiguous; choose one of: {}",
                candidates.join(", ")
            ),
        }
    }
}

impl Error for SymbolSelectionError {}

pub fn select_symbol<'analysis>(
    source_reference: &SourceReference,
    analysis: &'analysis FileAnalysis,
) -> Result<SymbolSelection<'analysis>, SymbolSelectionError> {
    if source_reference.relative_path != analysis.relative_path {
        return Err(SymbolSelectionError::FileMismatch {
            requested: source_reference.relative_path.clone(),
            analyzed: analysis.relative_path.clone(),
        });
    }
    let Some(requested_name) = source_reference.symbol_name.as_deref() else {
        return Ok(SymbolSelection::File(&analysis.symbols));
    };

    let matches = if requested_name.contains('.') {
        analysis
            .symbols
            .iter()
            .filter(|symbol| symbol.qualified_name == requested_name)
            .collect::<Vec<_>>()
    } else {
        analysis
            .symbols
            .iter()
            .filter(|symbol| symbol.name == requested_name)
            .collect::<Vec<_>>()
    };

    match matches.as_slice() {
        [] => Err(SymbolSelectionError::NotFound {
            name: requested_name.to_owned(),
        }),
        [symbol] => Ok(SymbolSelection::Symbol(symbol)),
        symbols => Err(SymbolSelectionError::Ambiguous {
            name: requested_name.to_owned(),
            candidates: symbols
                .iter()
                .map(|symbol| {
                    format!(
                        "@{}:{} (line {})",
                        analysis.relative_path.display(),
                        symbol.qualified_name,
                        symbol.line_range.start + 1
                    )
                })
                .collect(),
        }),
    }
}
