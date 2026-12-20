//! The `todo` command: the to-do list, a service written in Squire
//! (`components/todo.sq`), which the graph links to the shell as
//! `squire:todo/todos` (`wit/gen/squire-todo.wit`, generated from `components/todo.sq`).
//!
//! ```text
//! todo              the list
//! todo add TEXT     add TEXT to it
//! todo done N       mark item N done
//! ```
//!
//! Every function of the service returns a result, so if it traps the
//! command prints the error and the shell carries on.

use crate::squire::todo::todos::{self, Item};

const USAGE: &str = "todo takes nothing, add TEXT, or done N";

/// Run the `todo` command `line`, for the lines it prints.
pub fn command(line: &str) -> Vec<String> {
    run(line, &mut Service)
}

/// The service, apart from the parsing, for tests.
trait Todos {
    fn add(&mut self, text: &str) -> Result<Item, String>;
    fn finish(&mut self, id: u32) -> Result<Item, String>;
    fn all(&mut self) -> Result<Vec<Item>, String>;
}

struct Service;

impl Todos for Service {
    fn add(&mut self, text: &str) -> Result<Item, String> {
        todos::add(text)
    }
    fn finish(&mut self, id: u32) -> Result<Item, String> {
        todos::finish(id)
    }
    fn all(&mut self) -> Result<Vec<Item>, String> {
        todos::all()
    }
}

fn show(item: &Item) -> String {
    let mark = if item.done { 'x' } else { ' ' };
    format!("[{mark}] {} {}", item.id, item.text)
}

fn run(line: &str, service: &mut dyn Todos) -> Vec<String> {
    let words: Vec<&str> = line.split_whitespace().skip(1).collect();
    let result = match words.as_slice() {
        [] => service.all().map(|items| match items.is_empty() {
            true => vec!["nothing to do".into()],
            false => items.iter().map(show).collect(),
        }),
        ["add", text @ ..] => service.add(&text.join(" ")).map(|item| vec![show(&item)]),
        ["done", id] => match id.parse() {
            Ok(id) => service.finish(id).map(|item| vec![show(&item)]),
            Err(_) => Ok(vec![USAGE.into()]),
        },
        _ => Ok(vec![USAGE.into()]),
    };
    result.unwrap_or_else(|e| vec![format!("todo: {e}")])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list in the test, standing in for the service.
    #[derive(Default)]
    struct Fake(Vec<Item>);

    impl Todos for Fake {
        fn add(&mut self, text: &str) -> Result<Item, String> {
            if text.is_empty() {
                return Err("say what to do".into());
            }
            let item = Item {
                id: self.0.len() as u32 + 1,
                text: text.into(),
                done: false,
            };
            self.0.push(item.clone());
            Ok(item)
        }
        fn finish(&mut self, id: u32) -> Result<Item, String> {
            let item = self.0.get_mut(id as usize - 1).ok_or("no such item")?;
            item.done = true;
            Ok(item.clone())
        }
        fn all(&mut self) -> Result<Vec<Item>, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn todo_adds_finishes_and_lists() {
        let mut list = Fake::default();
        assert_eq!(run("todo", &mut list), ["nothing to do"]);
        assert_eq!(run("todo add  buy   milk", &mut list), ["[ ] 1 buy milk"]);
        assert_eq!(run("todo add eggs", &mut list), ["[ ] 2 eggs"]);
        assert_eq!(run("todo done 1", &mut list), ["[x] 1 buy milk"]);
        assert_eq!(run("todo", &mut list), ["[x] 1 buy milk", "[ ] 2 eggs"]);
        assert_eq!(run("todo add", &mut list), ["todo: say what to do"]);
        assert_eq!(run("todo done x", &mut list), [USAGE]);
        assert_eq!(run("todo frob", &mut list), [USAGE]);
    }
}
