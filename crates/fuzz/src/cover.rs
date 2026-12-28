//! Makes a compiled program count which parts of it run, so that the fuzzer can
//! tell an input that does something new from one that does not.
//!
//! The program gets one more memory with a byte for each place where its code can
//! branch to or fall through to, and adds 1 to that byte there.

use wasm_encoder::reencode::{Error, Reencode, utils};
use wasm_encoder::{
    CodeSection, ExportKind, ExportSection, Function, Instruction, MemArg, MemArgTarget, MemorySection,
    MemoryType, Module,
};
use wasmparser::{ExportSectionReader, FunctionBody, MemorySectionReader, Operator, Parser};

/// The export with the counts.
pub const COUNTS: &str = "squire-fuzz-counts";

/// The pages of its memory: more bytes than any program here has places.
const PAGES: u64 = 16;
pub const PLACES: usize = PAGES as usize * 65536;

/// A program that counts, and the numbers in its code. What it compares bytes
/// with is among those, which an input rarely hits by chance.
pub struct Covered {
    pub wasm: Vec<u8>,
    pub places: usize,
    pub numbers: Vec<u64>,
}

struct Cover {
    /// The index of the memory with the counts.
    memory: u32,
    places: usize,
    numbers: std::collections::BTreeSet<u64>,
}

impl Cover {
    fn count(&mut self, function: &mut Function) {
        let place = self.places as i32;
        self.places += 1;
        let at = MemArg {
            offset: 0,
            align: 0,
            target: MemArgTarget::Memory(self.memory),
            ordering: None,
        };
        function.instruction(&Instruction::I32Const(place));
        function.instruction(&Instruction::I32Const(place));
        function.instruction(&Instruction::I32Load8U(at));
        function.instruction(&Instruction::I32Const(1));
        function.instruction(&Instruction::I32Add);
        function.instruction(&Instruction::I32Store8(at));
    }
}

impl Reencode for Cover {
    type Error = std::convert::Infallible;

    fn parse_memory_section(
        &mut self,
        memories: &mut MemorySection,
        section: MemorySectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        self.memory = section.count();
        utils::parse_memory_section(self, memories, section)?;
        memories.memory(MemoryType {
            minimum: PAGES,
            maximum: Some(PAGES),
            memory64: false,
            shared: false,
            page_size_log2: None,
        });
        Ok(())
    }

    fn parse_export_section(
        &mut self,
        exports: &mut ExportSection,
        section: ExportSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        utils::parse_export_section(self, exports, section)?;
        exports.export(COUNTS, ExportKind::Memory, self.memory);
        Ok(())
    }

    fn parse_function_body(
        &mut self,
        code: &mut CodeSection,
        body: FunctionBody<'_>,
    ) -> Result<(), Error<Self::Error>> {
        let mut function = self.new_function_with_parsed_locals(&body)?;
        self.count(&mut function);
        let mut reader = body.get_operators_reader()?;
        while !reader.eof() {
            let operator = reader.read()?;
            let is_place = matches!(
                operator,
                Operator::Loop { .. }
                    | Operator::If { .. }
                    | Operator::Else
                    | Operator::End
                    | Operator::BrIf { .. }
                    | Operator::BrOnNull { .. }
                    | Operator::BrOnNonNull { .. }
                    | Operator::BrOnCast { .. }
                    | Operator::BrOnCastFail { .. }
            );
            match operator {
                Operator::I32Const { value } => _ = self.numbers.insert(value as u32 as u64),
                Operator::I64Const { value } => _ = self.numbers.insert(value as u64),
                _ => {}
            }
            function.instruction(&self.instruction(operator)?);
            // Nothing may come after the function's last `end`.
            if is_place && !reader.eof() {
                self.count(&mut function);
            }
        }
        code.function(&function);
        Ok(())
    }
}

/// The core module `wasm`, made to count.
pub fn covered(wasm: &[u8]) -> Result<Covered, String> {
    let mut cover = Cover {
        memory: 0,
        places: 0,
        numbers: Default::default(),
    };
    let mut module = Module::new();
    cover
        .parse_core_module(&mut module, Parser::new(0), wasm)
        .map_err(|e| format!("adding the counts: {e}"))?;
    if cover.places > PLACES {
        return Err(format!(
            "the program has {} places, more than {PLACES}",
            cover.places
        ));
    }
    Ok(Covered {
        wasm: module.finish(),
        places: cover.places,
        numbers: cover.numbers.into_iter().collect(),
    })
}
