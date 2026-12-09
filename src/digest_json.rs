use std::io::{self, Write};

use anyhow::Result;
use serde::Serialize;
use serde_json::{Serializer, ser::Formatter};

pub fn write(mut output: impl Write, value: &impl Serialize) -> Result<()> {
    let formatter = DigestFormatter { has_value: false };
    value.serialize(&mut Serializer::with_formatter(&mut output, formatter))?;
    output.write_all(b"\r\n")?;
    output.flush()?;
    Ok(())
}

struct DigestFormatter {
    has_value: bool,
}

impl Formatter for DigestFormatter {
    fn begin_array<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.has_value = false;
        writer.write_all(b"[")
    }

    fn end_array_value<W: Write + ?Sized>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }

    fn end_array<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(if self.has_value { b"]" } else { b"\r\n\r\n]" })
    }

    fn begin_object<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.has_value = false;
        writer.write_all(b"{")
    }

    fn end_object_value<W: Write + ?Sized>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }

    fn end_object<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(if self.has_value { b"}" } else { b"\r\n\r\n}" })
    }

    fn write_f64<W: Write + ?Sized>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        write!(writer, "{value}")
    }

    fn write_string_fragment<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (index, character) in fragment.char_indices() {
            if matches!(character,
                '\u{007f}'..='\u{009f}' | '\u{00ad}' | '\u{0600}'..='\u{0604}' | '\u{070f}'
                | '\u{17b4}'..='\u{17b5}' | '\u{200c}'..='\u{200f}' | '\u{2028}'..='\u{202f}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff0}'..='\u{ffff}'
            ) {
                writer.write_all(&fragment.as_bytes()[start..index])?;
                write!(writer, "\\u{:04x}", u32::from(character))?;
                start = index + character.len_utf8();
            }
        }
        writer.write_all(&fragment.as_bytes()[start..])
    }
}
