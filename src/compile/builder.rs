//! A program that is not finished yet.

use crate::Value;
use crate::vdbe::{Address, CursorId, Insn, Program, Reg};

/// A place in the program that a jump can use before the place is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Label(usize);

impl Label {
    /// Returns the number that an instruction holds until [`Builder::finish`].
    pub(super) fn address(self) -> Address {
        self.0
    }
}

/// Collects instructions, and gives out registers, cursors, and labels.
#[derive(Debug, Default)]
pub(super) struct Builder {
    code: Vec<Insn>,
    register_count: usize,
    accumulator_count: usize,
    cursor_count: usize,
    /// The address of each label, once it has one.
    labels: Vec<Option<Address>>,
    /// How the program finds its rows, for `EXPLAIN QUERY PLAN`.
    plan: Vec<String>,
}

impl Builder {
    pub(super) fn emit(&mut self, insn: Insn) {
        self.code.push(insn);
    }

    /// Emits an instruction that stores a fixed value.
    pub(super) fn load(&mut self, value: impl Into<Value>, dest: Reg) {
        let value = value.into();
        self.emit(Insn::Load { value, dest });
    }

    pub(super) fn add_to_plan(&mut self, detail: String) {
        self.plan.push(detail);
    }

    pub(super) fn register(&mut self) -> Reg {
        self.registers(1)
    }

    /// Returns the first of `count` registers that follow each other.
    pub(super) fn registers(&mut self, count: usize) -> Reg {
        let first = self.register_count;
        self.register_count += count;
        first
    }

    /// Returns the number of a new place for the state of an aggregate function.
    pub(super) fn accumulator(&mut self) -> usize {
        self.accumulator_count += 1;
        self.accumulator_count - 1
    }

    /// Returns the number of the next cursor. The program must open the cursors in this order.
    pub(super) fn cursor(&mut self) -> CursorId {
        self.cursor_count += 1;
        self.cursor_count - 1
    }

    pub(super) fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    /// Gives the label the address of the instruction that comes next.
    pub(super) fn place(&mut self, label: Label) {
        debug_assert!(self.labels[label.0].is_none(), "a label has one place");
        self.labels[label.0] = Some(self.code.len());
    }

    /// Replaces the labels in all jumps by addresses.
    pub(super) fn finish(mut self, columns: Vec<String>) -> Program {
        for insn in &mut self.code {
            if let Some(target) = insn.target_mut() {
                *target = self.labels[*target].expect("every label has a place at the end");
            }
        }
        Program {
            code: self.code,
            columns,
            register_count: self.register_count,
            accumulator_count: self.accumulator_count,
            plan: self.plan,
        }
    }
}
