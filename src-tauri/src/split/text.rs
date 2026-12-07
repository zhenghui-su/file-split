use super::{read_error, write_error};
use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, GB18030, GBK, UTF_16BE, UTF_16LE};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, Write};

const SAMPLE_SIZE: usize = 128 * 1024;

pub(super) fn inspect(mut file: File, csv: bool) -> Result<(u64, &'static str), String> {
    let mut sample = Vec::with_capacity(SAMPLE_SIZE);
    (&mut file)
        .take(SAMPLE_SIZE as u64)
        .read_to_end(&mut sample)
        .map_err(read_error)?;
    let fixed_encoding = Encoding::for_bom(&sample)
        .map(|(encoding, _)| encoding)
        .or_else(|| detect_utf16(&sample));
    let encoding =
        fixed_encoding.unwrap_or_else(|| guess_encoding(&sample, sample.len() < SAMPLE_SIZE));
    file.rewind().map_err(read_error)?;

    match count_rows(&mut file, csv, encoding) {
        Ok(rows) => Ok((rows, encoding.name())),
        Err(RowError::Encoding) if fixed_encoding.is_none() && sample.len() == SAMPLE_SIZE => {
            // The sample may contain only ASCII even when later rows use a legacy encoding.
            file.seek(io::SeekFrom::Start(SAMPLE_SIZE as u64))
                .map_err(read_error)?;
            let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
            detector.feed(&sample, false);
            let mut reader = BufReader::with_capacity(SAMPLE_SIZE, &mut file);
            loop {
                let bytes = reader.fill_buf().map_err(read_error)?;
                if bytes.is_empty() {
                    detector.feed(bytes, true);
                    break;
                }
                detector.feed(bytes, false);
                let size = bytes.len();
                reader.consume(size);
            }
            let encoding = normalize_encoding(detector.guess(None, Utf8Detection::Allow));
            file.rewind().map_err(read_error)?;
            Ok((count_rows(&mut file, csv, encoding)?, encoding.name()))
        }
        Err(error) => Err(error.into()),
    }
}

fn guess_encoding(sample: &[u8], at_eof: bool) -> &'static Encoding {
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(sample, at_eof);
    normalize_encoding(detector.guess(None, Utf8Detection::Allow))
}

fn normalize_encoding(encoding: &'static Encoding) -> &'static Encoding {
    if encoding == GBK { GB18030 } else { encoding }
}

fn detect_utf16(sample: &[u8]) -> Option<&'static Encoding> {
    let (mut even, mut odd) = (0, 0);
    for pair in sample.windows(2).step_by(2) {
        even += usize::from(pair[0] == 0 && pair[1] != 0);
        odd += usize::from(pair[1] == 0 && pair[0] != 0);
    }
    match (even, odd) {
        (0, 2..) => Some(UTF_16LE),
        (2.., 0) => Some(UTF_16BE),
        _ => None,
    }
}

fn count_rows(file: &mut File, csv: bool, encoding: &'static Encoding) -> Result<u64, RowError> {
    let mut reader = RowReader::new(file, csv, encoding).map_err(RowError::Other)?;
    let mut line = Vec::new();
    let mut rows = 0;
    while reader.read_row(&mut io::sink(), &mut line)? {
        rows += 1;
    }
    Ok(rows)
}

pub(super) struct RowReader<R> {
    input: BufReader<R>,
    csv: bool,
    encoding: &'static Encoding,
    bom: Vec<u8>,
}

pub(super) enum RowError {
    Encoding,
    Other(String),
}

impl From<RowError> for String {
    fn from(error: RowError) -> Self {
        match error {
            RowError::Encoding => "无法自动识别文本编码，或文件包含无效字符".into(),
            RowError::Other(message) => message,
        }
    }
}

#[derive(PartialEq)]
enum Field {
    Start,
    Unquoted,
    Quoted,
    AfterQuote,
}

impl<R: io::Read> RowReader<R> {
    pub(super) fn new(file: R, csv: bool, encoding: &'static Encoding) -> Result<Self, String> {
        if !encoding.is_ascii_compatible() && encoding != UTF_16LE && encoding != UTF_16BE {
            return Err(format!("暂不支持 {} 编码的文本文件", encoding.name()));
        }
        let mut input = BufReader::with_capacity(SAMPLE_SIZE, file);
        let prefix = input.fill_buf().map_err(read_error)?;
        let mut bom = Vec::new();
        if let Some((actual, length)) = Encoding::for_bom(prefix) {
            if actual != encoding {
                return Err("文件的编码标记与识别结果不同，请重新选择源文件".into());
            }
            bom.extend_from_slice(&prefix[..length]);
        }
        input.consume(bom.len());
        Ok(Self {
            input,
            csv,
            encoding,
            bom,
        })
    }

    pub(super) fn at_end(&mut self) -> Result<bool, String> {
        Ok(self.input.fill_buf().map_err(read_error)?.is_empty())
    }

    pub(super) fn bom(&self) -> &[u8] {
        &self.bom
    }

    // Decode for validation and CSV parsing, but write the original bytes.
    pub(super) fn read_row(
        &mut self,
        writer: &mut impl Write,
        line: &mut Vec<u8>,
    ) -> Result<bool, RowError> {
        let mut field = Field::Start;
        loop {
            line.clear();
            match self.encoding {
                encoding if encoding == UTF_16LE => {
                    read_utf16_line(&mut self.input, line, [b'\n', 0])
                }
                encoding if encoding == UTF_16BE => {
                    read_utf16_line(&mut self.input, line, [0, b'\n'])
                }
                _ => self.input.read_until(b'\n', line).map(|_| ()),
            }
            .map_err(|error| RowError::Other(read_error(error)))?;
            if line.is_empty() {
                if field == Field::Quoted {
                    return Err(RowError::Other("CSV 中存在未闭合的引号".into()));
                }
                return Ok(false);
            }
            let decoded = self
                .encoding
                .decode_without_bom_handling_and_without_replacement(line)
                .ok_or(RowError::Encoding)?;
            if decoded.contains('\0') {
                return Err(RowError::Encoding);
            }
            if self.csv {
                let content = decoded
                    .strip_suffix("\r\n")
                    .or_else(|| decoded.strip_suffix('\n'))
                    .unwrap_or(&decoded);
                for character in content.chars() {
                    field = match (field, character) {
                        (Field::Start | Field::AfterQuote, '"') => Field::Quoted,
                        (Field::Quoted, '"') => Field::AfterQuote,
                        (Field::Quoted, _) => Field::Quoted,
                        (_, ',') => Field::Start,
                        _ => Field::Unquoted,
                    };
                }
            }
            writer
                .write_all(line)
                .map_err(|error| RowError::Other(write_error(error)))?;
            if field != Field::Quoted {
                return Ok(true);
            }
        }
    }
}

fn read_utf16_line(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
    newline: [u8; 2],
) -> io::Result<()> {
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return Ok(());
        }
        let mut start = 0;
        if line.len() % 2 == 1 {
            let completes_newline = line.last() == Some(&newline[0]) && bytes[0] == newline[1];
            line.push(bytes[0]);
            start = 1;
            if completes_newline {
                input.consume(1);
                return Ok(());
            }
        }
        let end = bytes[start..]
            .windows(2)
            .step_by(2)
            .position(|pair| pair == newline);
        let length = end.map_or(bytes.len(), |index| start + (index + 1) * 2);
        line.extend_from_slice(&bytes[start..length]);
        input.consume(length);
        if end.is_some() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::inspect;
    use encoding_rs::{GB18030, UTF_8, UTF_16LE};
    use std::fs::{self, File};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn inspect_bytes(bytes: &[u8], extension: &str) -> (u64, String) {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "file-split-encoding-test-{}-{}.{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed),
            extension,
        ));
        fs::write(&path, bytes).unwrap();
        let result = inspect(File::open(&path).unwrap(), extension == "csv").unwrap();
        fs::remove_file(path).unwrap();
        (result.0, result.1.to_owned())
    }

    #[test]
    fn automatically_detects_utf8_gbk_and_big5() {
        let gbk = GB18030.encode("姓名\n张三\n李四").0.into_owned();
        let big5 = encoding_rs::BIG5.encode("姓名\n王小明").0.into_owned();
        assert_eq!(
            inspect_bytes("姓名\n张三\n李四".as_bytes(), "txt").1,
            UTF_8.name()
        );
        assert_eq!(inspect_bytes(&gbk, "txt").1, GB18030.name());
        assert_eq!(
            inspect_bytes(&big5, "csv"),
            (2, encoding_rs::BIG5.name().to_owned())
        );
    }

    #[test]
    fn detects_utf16_without_a_bom() {
        let text = "A\nB\nC";
        let bytes = text
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            inspect_bytes(&bytes, "txt"),
            (3, UTF_16LE.name().to_owned())
        );
    }
}
