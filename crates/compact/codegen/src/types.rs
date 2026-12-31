use std::collections::HashMap;
use std::fmt;

/// The `major.minor` of the compactc at `COMPACT_REV` in the root `Makefile`,
/// the only compiler whose `analyzed-ir.sexp` this generator reads. The
/// generator and the interpreter follow the IR and the runtime of that one
/// compiler. An artifact from another compiler version needs the midnight-rs
/// release that supports it.
///
/// The header's `language-version` and `runtime-version` are constants of the
/// compiler that wrote it, so they decide nothing.
///
/// When `COMPACT_REV` moves to a new `major.minor`, change this value too.
/// Until then, [`crate::artifact::load_str`] and `contract!` refuse the
/// regenerated devnet contracts.
pub const SUPPORTED_COMPILER_FAMILY: &str = "0.38";

/// The compiler target whose `analyzed-ir.sexp` this generator reads: the
/// ledger that the SDK builds transactions for.
///
/// One compactc writes artifacts for more than one ledger, and the versions in
/// the header do not tell them apart.
pub const SUPPORTED_TARGET: &str = "ledger-9";

/// A `compiler-version` that [`check_compiler_version`] refuses.
///
/// [`crate::artifact::load_str`] returns it, and the proc macro surfaces it as
/// a compile error.
#[derive(Debug)]
pub enum CompilerVersionError {
    /// The version is outside [`SUPPORTED_COMPILER_FAMILY`].
    Unsupported {
        /// The version string found in the file.
        found: String,
    },
    /// The version does not start with numeric `major.minor` components.
    Malformed {
        /// The version string found in the file.
        found: String,
    },
}

impl fmt::Display for CompilerVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompilerVersionError::Unsupported { found } => {
                let family = SUPPORTED_COMPILER_FAMILY;
                write!(
                    f,
                    "unsupported compiler-version `{found}` (supported: {family}.x); \
                     recompile the contract with compactc {family}.x (see \"Compile a contract\" \
                     in the midnight-rs README), or use a midnight-rs release that supports \
                     compactc {found}"
                )
            }
            CompilerVersionError::Malformed { found } => {
                write!(
                    f,
                    "malformed compiler-version `{found}`: expected a `major.minor[.patch]` version"
                )
            }
        }
    }
}

impl std::error::Error for CompilerVersionError {}

/// Check the `compiler-version` of an artifact, `found`, against
/// [`SUPPORTED_COMPILER_FAMILY`].
///
/// # Errors
///
/// [`CompilerVersionError::Malformed`] when `found` does not start with a
/// numeric `major.minor`, and [`CompilerVersionError::Unsupported`] when it
/// is of another family.
pub fn check_compiler_version(found: &str) -> Result<(), CompilerVersionError> {
    let family = version_family(found).ok_or_else(|| CompilerVersionError::Malformed {
        found: found.to_string(),
    })?;
    if family == SUPPORTED_COMPILER_FAMILY {
        Ok(())
    } else {
        Err(CompilerVersionError::Unsupported {
            found: found.to_string(),
        })
    }
}

/// Extract the numeric `major.minor` family from a version string.
fn version_family(version: &str) -> Option<String> {
    let mut parts = version.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if numeric(major) && numeric(minor) {
        Some(format!("{major}.{minor}"))
    } else {
        None
    }
}

#[derive(Debug)]
pub struct ContractInfo {
    /// The text of the artifact, which the bindings embed.
    pub text: String,
    /// The artifact that `text` holds. The fields below hold the parts of it
    /// that the generator reads.
    pub ir: crate::ir::AnalyzedIr,
    pub circuits: Vec<Circuit>,
    pub witnesses: Vec<crate::ir::Witness>,
    pub ledger: Vec<LedgerField>,
    /// The contract's constructor, lowered to a circuit with a unit result.
    ///
    /// `None` when the contract has no ledger, and for `(constructor ()
    /// (tuple))`, the form the compiler emits for a contract that declares no
    /// constructor. `Some(Err(_))` names the construct of the constructor that
    /// the interpreter cannot run.
    pub constructor: Option<Result<crate::ir::Circuit, String>>,
    /// The declarations of the structs that the contract exports, by struct
    /// name.
    pub struct_declarations: HashMap<String, StructDeclaration>,
}

impl ContractInfo {
    /// The constructor, when the contract has one that the interpreter can run.
    pub(crate) fn runnable_constructor(&self) -> Option<&crate::ir::Circuit> {
        self.constructor.as_ref()?.as_ref().ok()
    }
}

/// The declaration of a struct that the contract exports: its type
/// parameters, and its fields in terms of them.
///
/// The analyzed IR leaves out a size parameter. A field prints each use of
/// one as a fixed size.
#[derive(Debug)]
pub struct StructDeclaration {
    /// The type parameters in declaration order.
    pub type_params: Vec<String>,
    /// Each field with its type, in which a type parameter is a
    /// [`crate::ir::Type::TypeVar`].
    pub fields: Vec<(String, crate::ir::Type)>,
}

/// One field in a contract's on-chain state, read from a ledger binding of
/// the analyzed IR (`analyzed-ir.sexp`).
#[derive(Debug)]
pub struct LedgerField {
    pub name: String,
    pub index: FieldIndex,
    pub storage: StorageKind,
    /// Whether this field was declared with `export ledger` in the Compact
    /// source. Non-exported fields are still on-chain but are hidden from
    /// the generated SDK surface.
    pub exported: bool,
    /// Element type for `Cell`, `Set`, `NumberedSet`, `List`, `MerkleTree` and
    /// `HistoricMerkleTree` storage. Absent for `Counter` and `Map`.
    pub element_type: Option<crate::ir::Type>,
    /// Key type for `Map` storage. Absent otherwise.
    pub key: Option<crate::ir::Type>,
    /// Value type for `Map` storage: a value type or an inner ADT. Absent
    /// otherwise.
    pub value: Option<crate::ir::Type>,
    /// Depth of a `MerkleTree` / `HistoricMerkleTree`. Absent otherwise.
    pub depth: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Cell,
    Counter,
    Map,
    Set,
    NumberedSet,
    List,
    MerkleTree,
    HistoricMerkleTree,
}

impl std::fmt::Display for StorageKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StorageKind::Cell => "Cell",
            StorageKind::Counter => "Counter",
            StorageKind::Map => "Map",
            StorageKind::Set => "Set",
            StorageKind::NumberedSet => "NumberedSet",
            StorageKind::List => "List",
            StorageKind::MerkleTree => "MerkleTree",
            StorageKind::HistoricMerkleTree => "HistoricMerkleTree",
        })
    }
}

/// A ledger field index — either a single level or a multi-level B-tree path
/// (contracts with more than 15 fields batch into a B-tree).
#[derive(Debug, Clone)]
pub enum FieldIndex {
    Single(usize),
    Path(Vec<usize>),
}

#[derive(Debug)]
pub struct Circuit {
    /// The name the contract exports this circuit under. The definition's
    /// own identifier is the internal one the artifact uses.
    pub name: String,
    /// The circuit as the artifact defines it: arguments, result type, body,
    /// and the exported/pure/proof flags.
    pub def: crate::ir::Circuit,
}

impl Circuit {
    pub fn pure(&self) -> bool {
        self.def.pure
    }

    pub fn arguments(&self) -> &[crate::ir::Argument] {
        &self.def.arguments
    }

    pub fn result_type(&self) -> &crate::ir::Type {
        &self.def.result_type
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_version() {
        let msg = check_compiler_version("nightly").unwrap_err().to_string();
        assert!(msg.contains("malformed compiler-version"), "{msg}");
        assert!(msg.contains("nightly"), "{msg}");
    }
}
