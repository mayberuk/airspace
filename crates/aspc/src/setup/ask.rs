//! Questions on the person's terminal, never on stdin, which may be the script that runs setup.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::ops::RangeInclusive;

use crate::Failure;

const TRIES: usize = 3;

pub trait Ask {
    fn choose(
        &mut self,
        question: &str,
        choices: &[&str],
        default: usize,
    ) -> Result<usize, Failure>;
    fn confirm(&mut self, question: &str, default: bool) -> Result<bool, Failure>;
    fn number(&mut self, question: &str, range: RangeInclusive<u32>) -> Result<u32, Failure>;
}

pub struct Terminal<R, W> {
    input: R,
    output: W,
}

/// The controlling terminal, if there is one.
pub fn tty() -> Option<Terminal<BufReader<File>, File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let output = file.try_clone().ok()?;
    Some(Terminal {
        input: BufReader::new(file),
        output,
    })
}

fn unusable() -> Failure {
    Failure::usage("no usable answer; nothing was changed")
}

impl<R: BufRead, W: Write> Terminal<R, W> {
    fn until_usable<T>(
        &mut self,
        prompt: &str,
        read: impl Fn(&str) -> Option<T>,
    ) -> Result<T, Failure> {
        // Unbuffered, so `write!` would let a quick reply be echoed before the space.
        let prompt = format!("{prompt} ");
        for _ in 0..TRIES {
            self.output
                .write_all(prompt.as_bytes())
                .and_then(|()| self.output.flush())
                .map_err(|_| unusable())?;
            let mut line = String::new();
            if !matches!(self.input.read_line(&mut line), Ok(1..)) {
                break;
            }
            if let Some(answer) = read(line.trim()) {
                return Ok(answer);
            }
        }
        Err(unusable())
    }
}

impl<R: BufRead, W: Write> Ask for Terminal<R, W> {
    fn choose(
        &mut self,
        question: &str,
        choices: &[&str],
        default: usize,
    ) -> Result<usize, Failure> {
        writeln!(self.output, "{question}").map_err(|_| unusable())?;
        for (number, choice) in (1..).zip(choices) {
            writeln!(self.output, "  {number}  {choice}").map_err(|_| unusable())?;
        }
        self.until_usable(&format!("Choice [{}]:", default + 1), |line| {
            if line.is_empty() {
                return Some(default);
            }
            let number: usize = line.parse().ok()?;
            (1..=choices.len()).contains(&number).then(|| number - 1)
        })
    }

    fn confirm(&mut self, question: &str, default: bool) -> Result<bool, Failure> {
        let hint = if default { "[Y/n]" } else { "[y/N]" };
        self.until_usable(&format!("{question} {hint}"), |line| {
            match line.to_ascii_lowercase().as_str() {
                "" => Some(default),
                "y" | "yes" => Some(true),
                "n" | "no" => Some(false),
                _ => None,
            }
        })
    }

    fn number(&mut self, question: &str, range: RangeInclusive<u32>) -> Result<u32, Failure> {
        self.until_usable(question, |line| {
            line.parse().ok().filter(|number| range.contains(number))
        })
    }
}
