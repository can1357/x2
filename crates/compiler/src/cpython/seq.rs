//! Instruction sequences, labels, source locations and code-unit metadata: the data the
//! CPython pipeline stages hand each other (`Python/instruction_sequence.c`,
//! `pycore_instruction_sequence.h`, `_PyCompile_CodeUnitMetadata`).

use std::collections::HashMap;

use super::Const;
use super::opcode::{Opcode, flag};

/// A source range (`_Py_SourceLocation`): 1-based lines, 0-based UTF-8 byte columns; `-1`
/// for an unknown part.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Loc {
    /// First line.
    pub line: i32,
    /// Last line.
    pub end_line: i32,
    /// Column of the first byte.
    pub col: i32,
    /// Column one past the last byte.
    pub end_col: i32,
}

impl Loc {
    /// `NO_LOCATION`: an instruction without a source position.
    pub const NONE: Self = Self {
        line: -1,
        end_line: -1,
        col: -1,
        end_col: -1,
    };

    /// `NEXT_LOCATION`: take the location of the next instruction (line propagation).
    pub const NEXT: Self = Self {
        line: -2,
        end_line: -2,
        col: -2,
        end_col: -2,
    };

    /// `LOCATION(line, line, 0, 0)`-style whole-line location.
    pub const fn line(line: i32) -> Self {
        Self {
            line,
            end_line: line,
            col: 0,
            end_col: 0,
        }
    }
}

/// A jump target before layout (`_PyJumpTargetLabel`); [`Label::NONE`] is `NO_LABEL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Label(pub i32);

impl Label {
    /// `NO_LABEL`.
    pub const NONE: Self = Self(-1);

    /// `IS_JUMP_TARGET_LABEL`.
    pub const fn is_set(self) -> bool {
        self.0 != Self::NONE.0
    }
}

/// The handler an instruction's exceptions go to (`_PyExceptHandlerInfo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HandlerInfo {
    /// The handler's label or, after [`Sequence::apply_label_map`], instruction index; `-1`:
    /// none.
    pub label: i32,
    /// The stack depth at the handler.
    pub startdepth: i32,
    /// Whether the handler receives the offset of the raising instruction (`lasti`).
    pub preserve_lasti: bool,
}

impl HandlerInfo {
    /// No handler.
    pub const NONE: Self = Self {
        label: -1,
        startdepth: -1,
        preserve_lasti: false,
    };
}

/// One instruction (`_PyInstruction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instr {
    /// The opcode, real or pseudo.
    pub opcode: Opcode,
    /// The argument; a label id for jumps (`HAS_TARGET`) until the label map is applied.
    pub oparg: i32,
    /// Its source location.
    pub loc: Loc,
    /// Its exception handler.
    pub handler: HandlerInfo,
    /// Scratch for the assembler and `instr_sequence_to_cfg` (`i_target`).
    pub target: i32,
    /// Scratch for the assembler (`i_offset`).
    pub offset: i32,
}

/// `HAS_TARGET`: jumps and block pushes take a label argument.
pub const fn has_target(opcode: Opcode) -> bool {
    opcode.has(flag::JUMP) || is_block_push(opcode)
}

/// `IS_BLOCK_PUSH_OPCODE`.
pub const fn is_block_push(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::SETUP_FINALLY | Opcode::SETUP_WITH | Opcode::SETUP_CLEANUP
    )
}

/// An instruction sequence (`_PyInstructionSequence`) with its label map.
#[derive(Clone, Debug, Default)]
pub struct Sequence {
    /// The instructions.
    pub instrs: Vec<Instr>,
    next_free_label: i32,
    /// Label id → instruction index; `None` once applied.
    labelmap: Option<Vec<i32>>,
}

impl Sequence {
    /// An empty sequence.
    pub const fn new() -> Self {
        Self {
            instrs: Vec::new(),
            next_free_label: 0,
            labelmap: Some(Vec::new()),
        }
    }

    /// A sequence whose labels are already instruction indices (after
    /// [`Self::apply_label_map`]); flowgraph output uses this.
    pub const fn resolved(instrs: Vec<Instr>) -> Self {
        Self {
            instrs,
            next_free_label: 0,
            labelmap: None,
        }
    }

    /// `_PyInstructionSequence_NewLabel`.
    pub const fn new_label(&mut self) -> Label {
        self.next_free_label += 1;
        Label(self.next_free_label)
    }

    /// `_PyInstructionSequence_UseLabel`: `label` refers to the next instruction added.
    pub fn use_label(&mut self, label: Label) {
        let map = self.labelmap.as_mut().expect("label map applied");
        let index = label.0 as usize;
        if map.len() <= index {
            map.resize(index + 1, -111);
        }
        map[index] = self.instrs.len() as i32;
    }

    /// `_PyInstructionSequence_Addop`.
    pub fn addop(&mut self, opcode: Opcode, oparg: i32, loc: Loc) {
        debug_assert!(opcode.has(flag::ARG) || has_target(opcode) || oparg == 0);
        debug_assert!((0..1 << 30).contains(&oparg));
        self.instrs.push(Instr {
            opcode,
            oparg,
            loc,
            handler: HandlerInfo::NONE,
            target: 0,
            offset: 0,
        });
    }

    /// `_PyInstructionSequence_InsertInstruction`: inserts at `pos`, moving labels that refer
    /// to `pos` or later.
    pub fn insert(&mut self, pos: usize, opcode: Opcode, oparg: i32, loc: Loc) {
        self.instrs.insert(
            pos,
            Instr {
                opcode,
                oparg,
                loc,
                handler: HandlerInfo::NONE,
                target: 0,
                offset: 0,
            },
        );
        if let Some(map) = &mut self.labelmap {
            for target in map.iter_mut() {
                if *target >= pos as i32 {
                    *target += 1;
                }
            }
        }
    }

    /// `_PyInstructionSequence_ApplyLabelMap`: replaces label ids by instruction indices in
    /// jump arguments and handler labels.
    pub fn apply_label_map(&mut self) {
        let Some(map) = self.labelmap.take() else {
            return;
        };
        for instr in &mut self.instrs {
            if has_target(instr.opcode) {
                instr.oparg = map[instr.oparg as usize];
            }
            if instr.handler.label >= 0 {
                instr.handler.label = map[instr.handler.label as usize];
            }
        }
    }
}

/// An insertion-ordered set of names with their indices: CPython's `name → index` dicts
/// (`u_names`, `u_varnames`, `u_cellvars`, `u_freevars`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NameMap {
    names: Vec<Box<str>>,
    index: HashMap<Box<str>, u32>,
}

impl NameMap {
    /// The index of `name`, added at the end if absent (`_PyCompile_DictAddObj`).
    pub fn add(&mut self, name: &str) -> u32 {
        if let Some(&at) = self.index.get(name) {
            return at;
        }
        let at = self.names.len() as u32;
        self.names.push(name.into());
        self.index.insert(name.into(), at);
        at
    }

    /// The index of `name`, if present.
    pub fn get(&self, name: &str) -> Option<u32> {
        self.index.get(name).copied()
    }

    /// The names in index order.
    pub fn names(&self) -> &[Box<str>] {
        &self.names
    }

    /// Number of names.
    pub const fn len(&self) -> usize {
        self.names.len()
    }
}

/// What a code unit's later stages need to know besides its instructions
/// (`_PyCompile_CodeUnitMetadata`).
#[derive(Clone, Debug, Default)]
pub struct UnitMetadata {
    /// `u_name`.
    pub name: Box<str>,
    /// `u_qualname`.
    pub qualname: Box<str>,
    /// `u_consts`, in index order (deduplicated by [`Const::same_key`]).
    pub consts: Vec<Const>,
    /// `u_names`.
    pub names: NameMap,
    /// `u_varnames`.
    pub varnames: NameMap,
    /// `u_cellvars`.
    pub cellvars: NameMap,
    /// `u_freevars`.
    pub freevars: NameMap,
    /// `u_fasthidden`: names that are fast locals only while an inlined comprehension runs,
    /// with whether they currently are.
    pub fasthidden: HashMap<Box<str>, bool>,
    /// `u_argcount`.
    pub argcount: u32,
    /// `u_posonlyargcount`.
    pub posonlyargcount: u32,
    /// `u_kwonlyargcount`.
    pub kwonlyargcount: u32,
    /// `u_firstlineno`.
    pub firstlineno: i32,
}

impl UnitMetadata {
    /// The index of `value` in `u_consts`, added if absent (`_PyCompile_AddConst`).
    pub fn add_const(&mut self, value: Const) -> u32 {
        if let Some(at) = self.consts.iter().position(|c| c.same_key(&value)) {
            return at as u32;
        }
        self.consts.push(value);
        (self.consts.len() - 1) as u32
    }
}
