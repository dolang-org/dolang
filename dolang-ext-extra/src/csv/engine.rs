use std::str;

use csv_core::{ReadRecordResult, WriteResult};
use dolang::runtime::{
    Strand,
    error::{Error, Result},
    io::{IoResultExt as _, Read, Write},
};
use futures::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::csv::{
    config::{ReadConfig, WriteConfig},
    error::{DecodeKind, ErrorColumn, decode_error},
};

const READ_BUF_CAP: usize = 8192;
const INITIAL_OUT_CAP: usize = 1024;
const INITIAL_ENDS_CAP: usize = 64;

/// A single decoded CSV record with its 1-based line and record numbers.
pub(crate) struct DecodedRecord {
    pub(crate) fields: Vec<String>,
    pub(crate) line: usize,
    pub(crate) record: usize,
}

/// Sans-IO record assembler over [`csv_core::Reader`].
pub(crate) struct RecordParser {
    reader: csv_core::Reader,
    config: ReadConfig,
    output: Vec<u8>,
    ends: Vec<usize>,
    record_count: usize,
    expected_len: Option<usize>,
}

impl RecordParser {
    pub(crate) fn new(config: ReadConfig) -> Self {
        let reader = config.build_reader();
        Self {
            reader,
            config,
            output: vec![0u8; INITIAL_OUT_CAP],
            ends: vec![0usize; INITIAL_ENDS_CAP],
            record_count: 0,
            expected_len: None,
        }
    }

    pub(crate) fn config(&self) -> &ReadConfig {
        &self.config
    }

    pub(crate) fn record_count(&self) -> usize {
        self.record_count
    }

    pub(crate) fn line(&self) -> usize {
        self.reader.line() as usize
    }

    fn finish_record<'v, 's>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        start_line: usize,
        end_pos: usize,
        is_header: bool,
    ) -> Result<'v, 's, DecodedRecord> {
        self.record_count += 1;
        let record_num = self.record_count;

        if !self.config.flexible {
            match self.expected_len {
                None => self.expected_len = Some(end_pos),
                Some(expected) if expected != end_pos => {
                    return Err(decode_error(
                        strand,
                        DecodeKind::UnequalLengths,
                        start_line,
                        record_num,
                        ErrorColumn::None,
                        format!(
                            "CSV record {record_num} (line {start_line}) has {end_pos} field(s), expected {expected}"
                        ),
                    ));
                }
                Some(_) => {}
            }
        }

        let trim = if is_header {
            self.config.trim.trim_headers()
        } else {
            self.config.trim.trim_fields()
        };

        let mut fields = Vec::with_capacity(end_pos);
        let mut start = 0usize;
        for col in 0..end_pos {
            let end = self.ends[col];
            let slice = &self.output[start..end];
            start = end;
            let text = str::from_utf8(slice).map_err(|_| {
                decode_error(
                    strand,
                    DecodeKind::Utf8,
                    start_line,
                    record_num,
                    ErrorColumn::Index(col),
                    format!(
                        "CSV record {record_num} (line {start_line}), column {col}: invalid UTF-8"
                    ),
                )
            })?;
            let text = if trim { text.trim() } else { text };
            fields.push(text.to_owned());
        }

        Ok(DecodedRecord {
            fields,
            line: start_line,
            record: record_num,
        })
    }

    /// Reads the next record from an in-memory byte slice, advancing `input`.
    pub(crate) fn next_from_slice<'v, 's>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        input: &mut &[u8],
        is_header: bool,
    ) -> Result<'v, 's, Option<DecodedRecord>> {
        let mut out_pos = 0usize;
        let mut end_pos = 0usize;
        let mut start_line = None;

        loop {
            if start_line.is_none() {
                start_line = Some(self.reader.line() as usize);
            }
            let (res, nin, nout, nend) = self.reader.read_record(
                input,
                &mut self.output[out_pos..],
                &mut self.ends[end_pos..],
            );
            *input = &input[nin..];
            out_pos += nout;
            end_pos += nend;

            match res {
                ReadRecordResult::InputEmpty => {
                    // For an in-memory slice, empty input means EOF; continue once
                    // with `&[]` so `csv_core` flushes the final record or emits `End`.
                }
                ReadRecordResult::OutputFull => {
                    self.output.resize(self.output.len() * 2, 0);
                }
                ReadRecordResult::OutputEndsFull => {
                    self.ends.resize(self.ends.len() * 2, 0);
                }
                ReadRecordResult::Record => {
                    let line = start_line.unwrap_or(1);
                    return self
                        .finish_record(strand, line, end_pos, is_header)
                        .map(Some);
                }
                ReadRecordResult::End => return Ok(None),
            }
        }
    }
}

/// Async buffered CSV reader over a [`dolang::runtime::io::Read`] handle.
pub(crate) struct AsyncRecordReader {
    source: Box<dyn Read>,
    parser: RecordParser,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    eof: bool,
    bom_checked: bool,
}

impl AsyncRecordReader {
    pub(crate) fn new(source: Box<dyn Read>, config: ReadConfig) -> Self {
        Self {
            source,
            parser: RecordParser::new(config),
            buf: vec![0u8; READ_BUF_CAP],
            pos: 0,
            filled: 0,
            eof: false,
            bom_checked: false,
        }
    }

    pub(crate) fn config(&self) -> &ReadConfig {
        self.parser.config()
    }

    pub(crate) fn record_count(&self) -> usize {
        self.parser.record_count()
    }

    pub(crate) fn line(&self) -> usize {
        self.parser.line()
    }

    async fn fill_buf<'v, 's>(&mut self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
        if self.pos < self.filled || self.eof {
            return Ok(());
        }
        self.pos = 0;
        self.filled = 0;
        let n = self.source.read(&mut self.buf).await.into_do_io(strand)?;
        if n == 0 {
            self.eof = true;
        } else {
            self.filled = n;
        }
        Ok(())
    }

    async fn strip_bom<'v, 's>(&mut self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
        if self.bom_checked {
            return Ok(());
        }
        self.bom_checked = true;
        while self.filled - self.pos < 3 && !self.eof {
            let n = self
                .source
                .read(&mut self.buf[self.filled..])
                .await
                .into_do_io(strand)?;
            if n == 0 {
                self.eof = true;
            } else {
                self.filled += n;
            }
        }
        if self.buf[self.pos..self.filled].starts_with(b"\xEF\xBB\xBF") {
            self.pos += 3;
        }
        Ok(())
    }

    pub(crate) async fn next_record<'v, 's>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        is_header: bool,
    ) -> Result<'v, 's, Option<DecodedRecord>> {
        self.strip_bom(strand).await?;

        let mut out_pos = 0usize;
        let mut end_pos = 0usize;
        let mut start_line = None;

        loop {
            if self.pos == self.filled && !self.eof {
                self.fill_buf(strand).await?;
            }
            if start_line.is_none() {
                start_line = Some(self.parser.reader.line() as usize);
            }
            let input = if self.pos < self.filled {
                &self.buf[self.pos..self.filled]
            } else {
                &[]
            };
            let (res, nin, nout, nend) = self.parser.reader.read_record(
                input,
                &mut self.parser.output[out_pos..],
                &mut self.parser.ends[end_pos..],
            );
            self.pos += nin;
            out_pos += nout;
            end_pos += nend;

            match res {
                ReadRecordResult::InputEmpty => {
                    if self.pos == self.filled && !self.eof {
                        self.fill_buf(strand).await?;
                    }
                }
                ReadRecordResult::OutputFull => {
                    self.parser.output.resize(self.parser.output.len() * 2, 0);
                }
                ReadRecordResult::OutputEndsFull => {
                    self.parser.ends.resize(self.parser.ends.len() * 2, 0);
                }
                ReadRecordResult::Record => {
                    let line = start_line.unwrap_or(1);
                    return self
                        .parser
                        .finish_record(strand, line, end_pos, is_header)
                        .map(Some);
                }
                ReadRecordResult::End => return Ok(None),
            }
        }
    }
}

/// Sans-IO row formatter over [`csv_core::Writer`].
pub(crate) struct RecordFormatter {
    writer: csv_core::Writer,
    scratch: Vec<u8>,
}

impl RecordFormatter {
    pub(crate) fn new(config: &WriteConfig) -> Self {
        Self {
            writer: config.build_writer(),
            scratch: Vec::with_capacity(256),
        }
    }

    fn write_step(
        &mut self,
        out: &mut Vec<u8>,
        mut f: impl FnMut(&mut csv_core::Writer, &mut [u8]) -> (WriteResult, usize),
    ) {
        let mut buf = [0u8; 256];
        loop {
            let (res, nout) = f(&mut self.writer, &mut buf);
            out.extend_from_slice(&buf[..nout]);
            match res {
                WriteResult::InputEmpty => break,
                WriteResult::OutputFull => continue,
            }
        }
    }

    fn write_field(&mut self, field: &[u8], out: &mut Vec<u8>) {
        let mut input = field;
        let mut buf = [0u8; 512];
        loop {
            let (res, nin, nout) = self.writer.field(input, &mut buf);
            input = &input[nin..];
            out.extend_from_slice(&buf[..nout]);
            match res {
                WriteResult::InputEmpty => break,
                WriteResult::OutputFull => continue,
            }
        }
    }

    /// Appends one formatted CSV record (including line terminator) into `out`.
    pub(crate) fn format_row_into<S: AsRef<str>>(&mut self, fields: &[S], out: &mut Vec<u8>) {
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                self.write_step(out, |w, b| w.delimiter(b));
            }
            self.write_field(field.as_ref().as_bytes(), out);
        }
        self.write_step(out, |w, b| w.terminator(b));
    }

    /// Formats one row into an internal scratch buffer and writes it to `sink`.
    pub(crate) async fn write_row<'v, 's, S: AsRef<str>>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        sink: &mut Box<dyn Write>,
        fields: &[S],
    ) -> Result<'v, 's, ()> {
        self.scratch.clear();
        let mut scratch = std::mem::take(&mut self.scratch);
        self.format_row_into(fields, &mut scratch);
        let res = sink.write_all(&scratch).await.into_do_io(strand);
        self.scratch = scratch;
        res
    }
}

/// Validates and extracts a readable [`dolang::runtime::io::Read`] handle from `value`.
pub(crate) fn take_read<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &dolang::runtime::Value<'v>,
) -> Result<'v, 's, Box<dyn Read>> {
    let handle = dolang::runtime::io::get(strand, value, |strand, caps| {
        if !caps.contains(dolang::runtime::io::IoCaps::READ) {
            return Err(Error::value(strand, "expected a readable `Io`"));
        }
        Ok(())
    })
    .map_err(|e| {
        if e.kind() == dolang::runtime::error::ErrorKind::Unsupported {
            Error::type_error(strand, "expected an `Io`")
        } else {
            e
        }
    })?;
    Ok(handle.into_read().expect("stream is readable"))
}

/// Validates and extracts a writable [`dolang::runtime::io::Write`] handle from `value`.
pub(crate) fn take_write<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &dolang::runtime::Value<'v>,
) -> Result<'v, 's, Box<dyn Write>> {
    let handle = dolang::runtime::io::get(strand, value, |strand, caps| {
        if !caps.contains(dolang::runtime::io::IoCaps::WRITE) {
            return Err(Error::value(strand, "expected a writable `Io`"));
        }
        Ok(())
    })
    .map_err(|e| {
        if e.kind() == dolang::runtime::error::ErrorKind::Unsupported {
            Error::type_error(strand, "expected an `Io`")
        } else {
            e
        }
    })?;
    Ok(handle.into_write().expect("stream is writable"))
}
