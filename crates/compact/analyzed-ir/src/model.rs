//! The typed model of the analyzed IR. Names and field order mirror the
//! compiler's own language (`compiler/langs.ss` is the grammar) and the
//! ledger DSL notation (`compiler/<target>/midnight-ledger.ss`); nothing is
//! renamed.

use num_bigint::{BigInt, BigUint};

/// A compiler identifier, printed as the compiler prints it: `%name.uniq`
/// (temporaries and locals) or a plain symbol.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ident(pub String);

impl Ident {
    /// The source-level name: `%round.1` -> `round`.
    pub fn name(&self) -> &str {
        let s = self.0.strip_prefix('%').unwrap_or(&self.0);
        match s.rfind('.') {
            Some(i) if s[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &s[..i],
            _ => s,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalyzedIr {
    pub compiler_version: String,
    pub language_version: String,
    pub runtime_version: String,
    /// The ledger that the program is compiled for, such as `ledger-9`.
    pub target: String,
    /// Exported name -> internal identifier: exported circuits and exported
    /// ledger fields alike.
    pub exports: Vec<(String, Ident)>,
    pub contract_types: Vec<Type>,
    pub elements: Vec<ProgramElement>,
}

impl AnalyzedIr {
    pub fn circuits(&self) -> impl Iterator<Item = &Circuit> {
        self.elements.iter().filter_map(|e| match e {
            ProgramElement::Circuit(c) => Some(c),
            _ => None,
        })
    }
    pub fn circuit(&self, exported_name: &str) -> Option<&Circuit> {
        let id = &self.exports.iter().find(|(n, _)| n == exported_name)?.1;
        self.circuits().find(|c| &c.name == id)
    }
    pub fn witnesses(&self) -> impl Iterator<Item = &Witness> {
        self.elements.iter().filter_map(|e| match e {
            ProgramElement::Witness(w) => Some(w),
            _ => None,
        })
    }
    /// The witness that the source declares as `name`.
    pub fn witness(&self, name: &str) -> Option<&Witness> {
        self.witnesses().find(|w| w.name.name() == name)
    }
    pub fn natives(&self) -> impl Iterator<Item = &Native> {
        self.elements.iter().filter_map(|e| match e {
            ProgramElement::Native(n) => Some(n),
            _ => None,
        })
    }
    /// The constructor as a circuit with a unit result, so that an interpreter
    /// runs it as it runs a circuit. A contract with no ledger gets an empty
    /// one, as the compiler gives a contract that declares no constructor.
    ///
    /// Its name `constructor` is a Compact keyword, so no circuit, witness or
    /// native has it.
    pub fn constructor(&self) -> Circuit {
        let (arguments, body) = self.ledger().map_or_else(
            || (Vec::new(), Expr::Tuple(Vec::new())),
            |l| (l.constructor.arguments.clone(), l.constructor.body.clone()),
        );
        Circuit {
            name: Ident("constructor".to_string()),
            exported: false,
            pure: false,
            proof: false,
            arguments,
            result_type: Type::unit(),
            body,
        }
    }
    pub fn ledger(&self) -> Option<&LedgerDeclaration> {
        self.elements.iter().find_map(|e| match e {
            ProgramElement::PublicLedgerDeclaration(l) => Some(l),
            _ => None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramElement {
    Circuit(Circuit),
    Native(Native),
    Witness(Witness),
    KernelDeclaration(LedgerBinding),
    PublicLedgerDeclaration(LedgerDeclaration),
    ExportTypedef {
        name: String,
        type_vars: Vec<String>,
        ty: Type,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Circuit {
    pub name: Ident,
    pub exported: bool,
    pub pure: bool,
    pub proof: bool,
    pub arguments: Vec<Argument>,
    pub result_type: Type,
    pub body: Expr,
}

/// `read`, `write`, `update`, `remove` or `js-only`, and the coin-check
/// form that carries the two argument positions the check reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpClass {
    Plain(String),
    CoinCheck {
        name: String,
        coin: u64,
        recipient: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Native {
    pub name: Ident,
    /// The TypeScript runtime entry point, provenance for what the
    /// backend calls; an interpreter maps the name to its own builtin.
    pub entry: String,
    /// `circuit` or `witness`: witness-class natives also append to the
    /// private transcript.
    pub class: String,
    /// One type per distinct type parameter the native declares, in the
    /// order the runtime takes them, before the value arguments. A caller
    /// passes its own encoder for each.
    pub type_arguments: Vec<Type>,
    pub arguments: Vec<Argument>,
    pub result_type: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Witness {
    pub name: Ident,
    pub arguments: Vec<Argument>,
    pub result_type: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Argument {
    pub name: Ident,
    pub ty: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerDeclaration {
    pub fields: Vec<LedgerBinding>,
    pub constructor: Constructor,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerBinding {
    pub name: Ident,
    /// The state path from the ledger root; more than one index when more
    /// than fifteen fields force a nested layout.
    pub path: Vec<u64>,
    pub exported: bool,
    pub ty: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constructor {
    pub arguments: Vec<Argument>,
    pub body: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldType {
    Native,
    Base(Curve),
    Scalar(Curve),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Curve {
    Jubjub,
    Secp256k1,
    Secp256r1,
    Curve25519,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    Boolean,
    Field(FieldType),
    /// `maxval`, the inclusive upper bound; reaches 2^248-1.
    Unsigned(BigUint),
    Point(Curve),
    Bytes(u64),
    Opaque(String),
    Vector {
        len: u64,
        ty: Box<Type>,
    },
    Tuple(Vec<Type>),
    Struct {
        name: String,
        fields: Vec<(String, Type)>,
    },
    Enum {
        name: String,
        variants: Vec<String>,
    },
    Alias {
        nominal: bool,
        name: String,
        ty: Box<Type>,
    },
    Contract {
        name: String,
        circuits: Vec<ContractCircuit>,
    },
    /// A ledger ADT such as `Counter`, `__compact_Cell`, `Map`; the head is
    /// kept as printed and the set is open.
    Adt {
        name: String,
        args: Vec<AdtArg>,
    },
    TypeVar(String),
    Unknown,
}

impl Type {
    /// The unit type, which the language spells as the empty tuple.
    pub fn unit() -> Type {
        Type::Tuple(Vec::new())
    }

    /// `struct ContractAddress { bytes: Bytes<32> }`, the type the compiler
    /// puts in place of a contract type when it encodes a value.
    pub fn contract_address() -> Type {
        Type::Struct {
            name: "ContractAddress".to_string(),
            fields: vec![("bytes".to_string(), Type::Bytes(32))],
        }
    }

    /// The type with any alias wrappers removed. An alias is transparent to
    /// every value-level operation; only the source-level name differs.
    pub fn resolved(&self) -> &Type {
        let mut t = self;
        while let Type::Alias { ty, .. } = t {
            t = ty;
        }
        t
    }

    /// Whether this is the unit type (`(ttuple)`), the result type of a
    /// circuit that returns nothing.
    pub fn is_unit(&self) -> bool {
        matches!(self.resolved(), Type::Tuple(types) if types.is_empty())
    }

    /// The key and value types of a ledger `Map` ADT, or `None` for any other
    /// type.
    pub fn as_map(&self) -> Option<(&Type, &Type)> {
        match self {
            Type::Adt { name, args } if name == "Map" => match args.as_slice() {
                [AdtArg::Type(key), AdtArg::Type(value)] => Some((key, value)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The state that a ledger ADT starts with: the `initial-value` of its
    /// declaration in the compiler's `midnight-ledger.ss`. The compiler prints
    /// `(null t)` for the default of an ADT `t` and leaves this expansion to
    /// the consumer.
    ///
    /// Covers the ADTs that a ledger `Map` holds as values: `Counter`, `Map`,
    /// `Set`, `NumberedSet`, `List`, `MerkleTree` and `HistoricMerkleTree`.
    /// `None` for any other type.
    pub fn adt_initial_value(&self) -> Option<StateValue> {
        let Type::Adt { name, args } = self else {
            return None;
        };
        let zero = || {
            StateValue::Cell(Box::new(Operand::Align {
                value: BigUint::ZERO,
                bytes: 8,
            }))
        };
        let state = Operand::StateValue;
        let blank_tree = |depth: &u64| {
            state(StateValue::MerkleTree {
                depth: *depth,
                entries: Vec::new(),
            })
        };
        Some(match (name.as_str(), args.as_slice()) {
            ("Counter", []) => zero(),
            ("Map", [AdtArg::Type(_), AdtArg::Type(_)]) | ("Set", [AdtArg::Type(_)]) => {
                StateValue::Map(Vec::new())
            }
            ("NumberedSet", [AdtArg::Type(_)]) => {
                StateValue::Array(vec![state(zero()), state(StateValue::Map(Vec::new()))])
            }
            ("List", [AdtArg::Type(_)]) => StateValue::Array(vec![
                state(StateValue::Null),
                state(StateValue::Null),
                state(zero()),
            ]),
            ("MerkleTree", [AdtArg::Nat(depth), AdtArg::Type(_)]) => {
                StateValue::Array(vec![blank_tree(depth), state(zero())])
            }
            ("HistoricMerkleTree", [AdtArg::Nat(depth), AdtArg::Type(_)]) => {
                StateValue::Array(vec![
                    blank_tree(depth),
                    state(zero()),
                    state(StateValue::Map(Vec::new())),
                ])
            }
            _ => return None,
        })
    }

    /// A description of the first ADT or type variable in this type.
    ///
    /// Neither is a value type, so no consumer can execute a value that holds
    /// one. The search goes through vectors, aliases, tuples and struct
    /// fields. The result is `None` when the type holds neither.
    pub fn unsupported_part(&self) -> Option<String> {
        match self {
            Type::Adt { name, .. } => Some(format!("ADT type {name} in a value position")),
            Type::TypeVar(v) => Some(format!("type variable {v}")),
            Type::Vector { ty, .. } | Type::Alias { ty, .. } => ty.unsupported_part(),
            Type::Tuple(types) => types.iter().find_map(Type::unsupported_part),
            Type::Struct { fields, .. } => fields.iter().find_map(|(_, t)| t.unsupported_part()),
            _ => None,
        }
    }
}

/// The byte width that the compiler gives a `Uint` whose largest value is
/// `maxval`.
///
/// `compactc` emits `CompactTypeUnsignedInteger(maxval, max(1,
/// byte-length(maxval)))` with `byte-length(n) = ceil(integer-length(n) / 8)`,
/// and the canonical runtime uses that length as the `Bytes { length }`
/// alignment. So the width is the fewest bytes that hold the bound, not the
/// next primitive size: `Uint<24>` is 3 bytes and `Uint<48>` is 6. The
/// alignment takes part in `AlignedValue` equality, and `persistentHash` pads
/// each atom to its declared width, so a wider width gives a wrong digest.
///
/// A zero bound is one byte, because the ledger refuses an `(abytes 0)`
/// alignment as a malformed transcript (LFDT-Minokawa/compact#626). A
/// single-variant enum lowers to `Uint<0..1>`, so it is one byte too.
pub fn uint_byte_width(maxval: &BigUint) -> usize {
    match maxval.bits() {
        0 => 1,
        bits => (bits as usize).div_ceil(8),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdtArg {
    Nat(u64),
    Type(Type),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractCircuit {
    pub name: String,
    pub pure: bool,
    pub argument_types: Vec<Type>,
    pub result_type: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Literal {
    Int(BigInt),
    Bool(bool),
    Bytes(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TupleArg {
    Single(Expr),
    Spread { len: u64, expr: Expr },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapArg {
    pub expr: Expr,
    pub ty: Type,
    pub element_ty: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fun {
    Ref(Ident),
    Circuit {
        arguments: Vec<Argument>,
        result_type: Type,
        body: Box<Expr>,
    },
}

/// A symbolic element of a ledger field's access path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathElement {
    Index(u64),
    Computed { ty: Box<Type>, expr: Box<Expr> },
}

/// One instruction of the Impact VM, named as the ledger DSL writes it.
///
/// The macro keeps the spelling and the variant in one place, so a name can
/// never disagree with the variant it parses to. [`OpName::Unknown`] holds a
/// name this build does not know: a newer compiler may emit an instruction
/// the VM has grown, and an artifact carrying one still loads. The consumer
/// decides what to do with it when the circuit runs.
macro_rules! op_names {
    ($($variant:ident => $name:literal,)*) => {
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum OpName {
            $($variant,)*
            Unknown(String),
        }

        impl OpName {
            /// Every instruction the VM defines, in declaration order.
            pub const ALL: &'static [OpName] = &[$(OpName::$variant,)*];

            pub fn as_str(&self) -> &str {
                match self {
                    $(OpName::$variant => $name,)*
                    OpName::Unknown(name) => name,
                }
            }
        }

        impl From<&str> for OpName {
            fn from(name: &str) -> Self {
                match name {
                    $($name => OpName::$variant,)*
                    other => OpName::Unknown(other.to_string()),
                }
            }
        }
    };
}

op_names! {
    Add => "add",
    Addi => "addi",
    And => "and",
    Branch => "branch",
    Ckpt => "ckpt",
    Concat => "concat",
    Dup => "dup",
    Eq => "eq",
    Idx => "idx",
    Ins => "ins",
    Jmp => "jmp",
    Log => "log",
    Lt => "lt",
    Member => "member",
    Neg => "neg",
    New => "new",
    Noop => "noop",
    Or => "or",
    Pop => "pop",
    Popeq => "popeq",
    Push => "push",
    Rem => "rem",
    Root => "root",
    Size => "size",
    Sub => "sub",
    Subi => "subi",
    Swap => "swap",
    Type => "type",
}

impl std::fmt::Display for OpName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One expanded Impact VM instruction, `(op (arg value) ...)`. The
/// instruction set is open; a consumer must refuse an instruction it does
/// not implement rather than skip it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    pub op: OpName,
    pub args: Vec<(String, Operand)>,
}

impl Instruction {
    pub fn arg(&self, name: &str) -> Option<&Operand> {
        self.args.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
}

/// An instruction operand, in the ledger DSL's notation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operand {
    Int(BigInt),
    Bool(bool),
    Str(String),
    /// `(align value bytes)`: an aligned constant.
    Align {
        value: BigUint,
        bytes: u64,
    },
    /// `(stack)`: the value already on the VM stack.
    Stack,
    /// `(void)`.
    Void,
    /// `(value->int x)`.
    ValueToInt(Box<Operand>),
    /// `(null type)`: the default instance of a type.
    Null(Type),
    /// `(leaf-hash x)`.
    LeafHash(Box<Operand>),
    /// `(coin-commit coin recipient)`.
    CoinCommit(Box<Operand>, Box<Operand>),
    /// `(aligned-concat x ...)`.
    AlignedConcat(Vec<Operand>),
    StateValue(StateValue),
    /// An expression the consumer evaluates at run time.
    Expr(Box<Expr>),
    /// A plain list of operands, for example an `idx` path.
    List(Vec<Operand>),
}

impl Operand {
    /// Whether the operand is the default value of `t`, in either form the
    /// compiler prints: `(default t)` from `default<T>`, or `(null t)`.
    pub fn is_default_of(&self, t: &Type) -> bool {
        match self {
            Operand::Expr(e) => matches!(e.as_ref(), Expr::Default(d) if d == t),
            Operand::Null(d) => d == t,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateValue {
    Null,
    Cell(Box<Operand>),
    /// `(state-value ADT value type)`. The type tells a consumer whether the
    /// value is already a public ADT or needs a cell around it.
    Adt(Box<Operand>, Type),
    Array(Vec<Operand>),
    Map(Vec<(Operand, Operand)>),
    MerkleTree {
        depth: u64,
        entries: Vec<(Operand, Operand)>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    Quote(Literal),
    VarRef(Ident),
    Default(Type),
    If {
        cond: Box<Expr>,
        then: Box<Expr>,
        els: Box<Expr>,
    },
    EltRef {
        expr: Box<Expr>,
        elt: String,
        index: u64,
    },
    EnumRef {
        ty: Type,
        elt: String,
    },
    Tuple(Vec<TupleArg>),
    VectorLit(Vec<TupleArg>),
    TupleRef {
        expr: Box<Expr>,
        index: u64,
    },
    TupleSlice {
        ty: Type,
        expr: Box<Expr>,
        index: u64,
        len: u64,
    },
    VectorRef {
        ty: Type,
        expr: Box<Expr>,
        index: Box<Expr>,
    },
    VectorSlice {
        ty: Type,
        expr: Box<Expr>,
        index: Box<Expr>,
        len: u64,
    },
    BytesRef {
        ty: Type,
        expr: Box<Expr>,
        index: Box<Expr>,
    },
    BytesSlice {
        ty: Type,
        expr: Box<Expr>,
        index: Box<Expr>,
        len: u64,
    },
    Add {
        ty: Type,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Sub {
        ty: Type,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Mul {
        ty: Type,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Lt {
        bits: u64,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Le {
        bits: u64,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Gt {
        bits: u64,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ge {
        bits: u64,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Eq {
        ty: Type,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Neq {
        ty: Type,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Map {
        len: u64,
        fun: Fun,
        args: Vec<MapArg>,
    },
    Fold {
        len: u64,
        fun: Fun,
        init: Box<Expr>,
        init_ty: Type,
        args: Vec<MapArg>,
    },
    Call {
        name: Ident,
        args: Vec<Expr>,
    },
    New {
        ty: Type,
        elements: Vec<Expr>,
    },
    Seq(Vec<Expr>),
    LetStar {
        bindings: Vec<(Argument, Expr)>,
        body: Box<Expr>,
    },
    Assert {
        expr: Box<Expr>,
        message: String,
    },
    FieldToBytes {
        len: u64,
        field_type: FieldType,
        expr: Box<Expr>,
    },
    CastFromBytes {
        ty: Type,
        len: u64,
        expr: Box<Expr>,
    },
    VectorToBytes {
        len: u64,
        expr: Box<Expr>,
    },
    BytesToVector {
        len: u64,
        expr: Box<Expr>,
    },
    CastFromEnum {
        ty: Type,
        from: Type,
        expr: Box<Expr>,
    },
    CastToEnum {
        ty: Type,
        from: Type,
        expr: Box<Expr>,
    },
    CastToField {
        field_type: FieldType,
        from: Type,
        expr: Box<Expr>,
    },
    CastFromField {
        maxval: BigUint,
        field_type: FieldType,
        expr: Box<Expr>,
    },
    SafeCast {
        ty: Type,
        from: Type,
        expr: Box<Expr>,
    },
    DowncastUnsigned {
        from_maxval: BigUint,
        to_maxval: BigUint,
        expr: Box<Expr>,
    },
    /// The standard library's `serialize<ty, len>`: the bytes of the format
    /// version, the raw bytes of the value, and zeros up to `len`.
    Serialize {
        /// The major and the minor version.
        version: [u8; 2],
        len: u64,
        ty: Type,
        expr: Box<Expr>,
    },
    /// The raw bytes of a value, `len` of them. An event payload has this form.
    SerializeRaw {
        len: u64,
        ty: Type,
        expr: Box<Expr>,
    },
    /// The standard library's `deserialize<ty, len>`, the inverse of
    /// [`Expr::Serialize`].
    Deserialize {
        /// The major and the minor version.
        version: [u8; 2],
        len: u64,
        ty: Type,
        expr: Box<Expr>,
    },
    ContractCall {
        circuit: String,
        receiver: Box<Expr>,
        contract_type: Type,
        args: Vec<Expr>,
    },
    Emit {
        event_version: u64,
        event_tag: u64,
        len: u64,
        payload: Box<Expr>,
        instructions: Vec<Instruction>,
    },
    PublicLedger {
        field: Ident,
        /// What the operation does to the ledger. A coin-check class also
        /// names the argument positions holding the coin and the recipient:
        /// the runtime checks the coin commitment before it runs the
        /// instructions, and that check is not one of them.
        op_class: OpClass,
        path: Vec<PathElement>,
        op: String,
        result_type: Type,
        instructions: Vec<Instruction>,
        args: Vec<Expr>,
    },
    Return(Box<Expr>),
}

#[cfg(test)]
mod op_name_tests {
    use super::*;

    #[test]
    fn a_name_this_build_does_not_know_is_kept_verbatim() {
        let unknown = OpName::from("sha3");
        assert_eq!(unknown, OpName::Unknown("sha3".to_string()));
        assert_eq!(unknown.as_str(), "sha3");
    }
}

#[cfg(test)]
mod type_tests {
    use super::*;

    #[test]
    fn resolved_strips_every_alias_layer() {
        let aliased = Type::Alias {
            nominal: true,
            name: "JobId".to_string(),
            ty: Box::new(Type::Alias {
                nominal: false,
                name: "Inner".to_string(),
                ty: Box::new(Type::Bytes(32)),
            }),
        };
        assert!(matches!(aliased.resolved(), Type::Bytes(32)));
        assert!(matches!(Type::Boolean.resolved(), Type::Boolean));
    }

    #[test]
    fn unit_is_the_empty_tuple_through_aliases() {
        assert!(Type::unit().is_unit());
        assert!(
            Type::Alias {
                nominal: true,
                name: "Nothing".to_string(),
                ty: Box::new(Type::unit()),
            }
            .is_unit()
        );
        assert!(!Type::Tuple(vec![Type::Boolean]).is_unit());
    }
}
