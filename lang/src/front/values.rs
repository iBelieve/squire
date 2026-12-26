//! The values of a program that cross between the part in Squire, which works
//! them out, and this one: `lang/parser/run_data.sq` says how they are written.

use super::wire::Values;
use crate::types::Width;
use crate::value::{Fields, Held, Value};
use std::rc::Rc;

/// Reads a value that was given.
pub fn read(given: &Values) -> Value {
    Reader { given, at: 0 }.value()
}

struct Reader<'a> {
    given: &'a Values,
    at: usize,
}

impl Reader<'_> {
    fn number(&mut self) -> usize {
        self.at += 1;
        self.given.numbers[self.at - 1] as usize
    }

    fn text(&mut self) -> Rc<str> {
        let n = self.number();
        self.given.texts[n].as_str().into()
    }

    fn bits(&mut self) -> i64 {
        let low = self.number() as u64;
        (low | (self.number() as u64) << 32) as i64
    }

    fn list(&mut self) -> Rc<[Value]> {
        (0..self.number()).map(|_| self.value()).collect()
    }

    fn fields(&mut self) -> Fields {
        (0..self.number()).map(|_| (self.text(), self.value())).collect()
    }

    fn value(&mut self) -> Value {
        match self.number() {
            0 => Value::Nil,
            1 => Value::Bool(self.number() == 1),
            2 => {
                let width = Width::ALL[self.number()];
                Value::Int(width, width.value(self.bits() as u64))
            }
            3 => {
                let n = self.number();
                Value::Float(self.given.floats[n])
            }
            4 => Value::Char(char::from_u32(self.number() as u32).expect("it was a character")),
            5 => Value::Str(self.text()),
            6 => {
                let n = self.number();
                Value::Bytes(self.given.bytes[n].as_slice().into())
            }
            7 => Value::List(self.list()),
            8 => Value::Tuple(self.list()),
            9 => {
                let name = self.text();
                Value::Record(name, self.fields())
            }
            10 => {
                let name = self.text();
                let held = match self.number() {
                    0 => Held::Nothing,
                    1 => Held::One(self.value().into()),
                    _ => {
                        let _ = (self.number(), self.text());
                        Held::Fields(self.fields())
                    }
                };
                Value::Case(name, held)
            }
            tag => unreachable!("no value has the number {tag}"),
        }
    }
}
