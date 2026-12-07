use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, Metadata};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use text::RowReader;

mod text;
mod xlsx;

const SOURCE_CHANGED: &str = "源文件已发生变化，请重新选择文件后再分割";
const MAX_SEQUENCE: u64 = 9_007_199_254_740_991;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    path: String,
    name: String,
    extension: String,
    directory: String,
    size: u64,
    lines: u64,
    version: String,
    encoding: Option<&'static str>,
    data_lines: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitRequest {
    path: String,
    version: String,
    encoding: Option<String>,
    data_lines: u64,
    output_directory: String,
    base_name: String,
    delete_source: bool,
    start_number: u64,
    mode: Mode,
    amount: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Parts,
    Lines,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitResult {
    files: u64,
    source_deleted: bool,
    deletion_error: Option<String>,
}

pub fn inspect(path: &str) -> Result<FileInfo, String> {
    let source = Path::new(path);
    let (name, extension) = file_format(source)?;
    let (file, metadata) = open_source(source)?;
    let version = file_version(&metadata);
    let (lines, data_lines, encoding) = if extension.eq_ignore_ascii_case("xlsx") {
        let (lines, headers) = xlsx::count_rows(file)?;
        (lines, lines - headers, None)
    } else {
        let csv = extension.eq_ignore_ascii_case("csv");
        let (lines, encoding) = text::inspect(file, csv)?;
        (lines, lines.saturating_sub(u64::from(csv)), Some(encoding))
    };
    verify_source(source, &version)?;

    Ok(FileInfo {
        path: path.to_owned(),
        name: name.to_owned(),
        extension: format!(".{extension}"),
        directory: source
            .parent()
            .unwrap_or(Path::new("."))
            .to_string_lossy()
            .into_owned(),
        size: metadata.len(),
        lines,
        data_lines,
        version,
        encoding,
    })
}

pub fn run(request: SplitRequest, mut progress: impl FnMut(u64)) -> Result<SplitResult, String> {
    let source = Path::new(&request.path);
    let (_, extension) = file_format(source)?;
    let directory = Path::new(&request.output_directory);
    if !directory.is_absolute() || !directory.is_dir() {
        return Err("请选择有效的输出文件夹".into());
    }
    let base_name = request.base_name.trim();
    if base_name.is_empty()
        || matches!(base_name, "." | "..")
        || base_name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || base_name.chars().any(char::is_control)
    {
        return Err("请输入有效的输出文件名，文件名不能包含路径分隔符或特殊字符".into());
    }
    let (file, metadata) = open_source(source)?;
    if file_version(&metadata) != request.version {
        return Err(SOURCE_CHANGED.into());
    }
    if request.data_lines == 0 || request.amount == 0 {
        return Err("源文件必须有可分割的数据行，分割参数必须大于 0".into());
    }
    let (parts, rows_per_part, extra_rows) = match request.mode {
        Mode::Parts if request.amount > request.data_lines => {
            return Err("分割份数不能超过可分割的数据行数".into());
        }
        Mode::Parts => (
            request.amount,
            request.data_lines / request.amount,
            request.data_lines % request.amount,
        ),
        Mode::Lines => (
            request.data_lines.div_ceil(request.amount),
            request.amount,
            0,
        ),
    };
    if request.start_number.saturating_add(parts - 1) > MAX_SEQUENCE {
        return Err("输出序号超出支持范围".into());
    }

    let plan = SplitPlan {
        parts,
        rows_per_part,
        extra_rows,
        total: request.data_lines,
    };
    let mut outputs = OutputFiles {
        directory,
        base_name,
        extension,
        start: request.start_number,
        paths: Vec::new(),
        keep: false,
    };
    let mut written = 0;
    let update_interval = request.data_lines.div_ceil(100);
    let report_row = || {
        written += 1;
        if written % update_interval == 0 || written == request.data_lines {
            progress(written);
        }
    };
    if extension.eq_ignore_ascii_case("xlsx") {
        xlsx::write_parts(file, &plan, &mut outputs, report_row)?;
    } else {
        let encoding = request
            .encoding
            .as_deref()
            .and_then(|label| Encoding::for_label(label.as_bytes()))
            .ok_or("请重新选择源文件以识别文本编码")?;
        write_text_parts(
            file,
            extension.eq_ignore_ascii_case("csv"),
            encoding,
            &plan,
            &mut outputs,
            report_row,
        )?;
    }

    #[cfg(unix)]
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(write_error)?;
    verify_source(source, &request.version)?;

    // All fragments are saved. If deleting the source fails, keep the completed output.
    outputs.keep = true;
    let deletion_error = if request.delete_source {
        fs::remove_file(source).err().map(|error| error.to_string())
    } else {
        None
    };
    Ok(SplitResult {
        files: parts,
        source_deleted: request.delete_source && deletion_error.is_none(),
        deletion_error,
    })
}

struct SplitPlan {
    parts: u64,
    rows_per_part: u64,
    extra_rows: u64,
    total: u64,
}

impl SplitPlan {
    fn rows(&self, index: u64) -> u64 {
        let assigned = index * self.rows_per_part + index.min(self.extra_rows);
        (self.rows_per_part + u64::from(index < self.extra_rows)).min(self.total - assigned)
    }
}

fn write_text_parts(
    file: File,
    csv: bool,
    encoding: &'static Encoding,
    plan: &SplitPlan,
    outputs: &mut OutputFiles<'_>,
    mut report_row: impl FnMut(),
) -> Result<(), String> {
    let mut reader = RowReader::new(file, csv, encoding)?;
    let mut line = Vec::new();
    let mut header = Vec::new();
    if csv && !reader.read_row(&mut header, &mut line)? {
        return Err(SOURCE_CHANGED.into());
    }
    for index in 0..plan.parts {
        let mut writer = BufWriter::new(outputs.create(index)?);
        writer.write_all(reader.bom()).map_err(write_error)?;
        writer.write_all(&header).map_err(write_error)?;
        for _ in 0..plan.rows(index) {
            if !reader.read_row(&mut writer, &mut line)? {
                return Err(SOURCE_CHANGED.into());
            }
            report_row();
        }
        writer.flush().map_err(write_error)?;
        writer.get_ref().sync_all().map_err(write_error)?;
    }
    if !reader.at_end()? {
        return Err(SOURCE_CHANGED.into());
    }
    Ok(())
}

fn file_format(path: &Path) -> Result<(&str, &str), String> {
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or("无法识别源文件名")?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    match extension.to_ascii_lowercase().as_str() {
        "csv" | "txt" | "xlsx" => Ok((name, extension)),
        _ => Err("请选择 CSV、XLSX 或 TXT 文件".into()),
    }
}

fn open_source(path: &Path) -> Result<(File, Metadata), String> {
    let path_metadata = fs::symlink_metadata(path).map_err(read_error)?;
    if !path.is_absolute() || !path_metadata.is_file() {
        return Err("请选择一个本地普通文件".into());
    }
    let file = File::open(path).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    if file_version(&metadata) != file_version(&path_metadata) {
        return Err(SOURCE_CHANGED.into());
    }
    Ok((file, metadata))
}

fn file_version(metadata: &Metadata) -> String {
    let version = format!(
        "{}:{:?}:{:?}",
        metadata.len(),
        metadata.modified(),
        metadata.created()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{version}:{}:{}", metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    version
}

fn verify_source(path: &Path, version: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && file_version(&metadata) == version => Ok(()),
        _ => Err(SOURCE_CHANGED.into()),
    }
}

fn read_error(error: io::Error) -> String {
    format!("无法读取源文件：{error}")
}

fn write_error(error: io::Error) -> String {
    format!("无法保存分割文件：{error}")
}

struct OutputFiles<'a> {
    directory: &'a Path,
    base_name: &'a str,
    extension: &'a str,
    start: u64,
    paths: Vec<PathBuf>,
    keep: bool,
}

impl OutputFiles<'_> {
    fn create(&mut self, index: u64) -> Result<File, String> {
        let name = format!(
            "{}-{}.{}",
            self.base_name,
            self.start + index,
            self.extension
        );
        let path = self.directory.join(&name);
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    format!("输出文件「{name}」已存在，请更改保存位置、文件名或起始序号")
                } else {
                    write_error(error)
                }
            })?;
        self.paths.push(path);
        Ok(file)
    }
}

impl Drop for OutputFiles<'_> {
    fn drop(&mut self) {
        if !self.keep {
            for path in &self.paths {
                let _ = fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Mode, SplitRequest, inspect, run};
    use calamine::{Data, Reader, Xlsx, open_workbook};
    use rust_xlsxwriter::{Format, Formula, Workbook};
    use std::fs;
    use std::io::{BufWriter, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "file-split-test-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }

        fn source(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn request(source: &Path, directory: &TestDirectory, mode: Mode, amount: u64) -> SplitRequest {
        let info = inspect(source.to_str().unwrap()).unwrap();
        SplitRequest {
            path: info.path,
            version: info.version,
            encoding: info.encoding.map(str::to_owned),
            data_lines: info.data_lines,
            output_directory: directory.0.to_str().unwrap().to_owned(),
            base_name: "结果".into(),
            delete_source: true,
            start_number: 20,
            mode,
            amount,
        }
    }

    #[test]
    fn balances_exact_parts_and_preserves_csv_records() {
        let directory = TestDirectory::new();
        let source = directory.source(
            "table.csv",
            "\u{feff}name,note\r\n张三,\"first\r\nsecond\"\r\n李四,ok\r\n王五,ok\r\n赵六,ok"
                .as_bytes(),
        );
        let request = request(&source, &directory, Mode::Parts, 2);
        assert_eq!(request.data_lines, 4);

        let result = run(request, |_| {}).unwrap();

        assert_eq!(result.files, 2);
        assert!(result.source_deleted);
        assert!(result.deletion_error.is_none());
        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(directory.0.join("结果-20.csv")).unwrap(),
            "\u{feff}name,note\r\n张三,\"first\r\nsecond\"\r\n李四,ok\r\n",
        );
        assert_eq!(
            fs::read_to_string(directory.0.join("结果-21.csv")).unwrap(),
            "\u{feff}name,note\r\n王五,ok\r\n赵六,ok",
        );
    }

    #[test]
    fn preserves_source_when_deletion_is_unchecked() {
        let directory = TestDirectory::new();
        let source = directory.source("table.txt", b"first\nsecond\n");
        let mut request = request(&source, &directory, Mode::Lines, 1);
        request.delete_source = false;

        let result = run(request, |_| {}).unwrap();

        assert_eq!(result.files, 2);
        assert!(!result.source_deleted);
        assert!(result.deletion_error.is_none());
        assert_eq!(fs::read(source).unwrap(), b"first\nsecond\n");
        assert_eq!(
            fs::read(directory.0.join("结果-20.txt")).unwrap(),
            b"first\n"
        );
        assert_eq!(
            fs::read(directory.0.join("结果-21.txt")).unwrap(),
            b"second\n"
        );
    }

    #[test]
    fn preserves_gbk_and_utf16_csv_bytes_and_repeats_header() {
        let header = "姓名,备注\r\n";
        let first = "张三,\"第一行\r\n第二行\"\r\n";
        let second = "李四,结束";
        for encoding in [
            encoding_rs::GBK,
            encoding_rs::UTF_16LE,
            encoding_rs::UTF_16BE,
        ] {
            let directory = TestDirectory::new();
            let encode = |text: &str| {
                let mut bytes = Vec::new();
                if encoding == encoding_rs::UTF_16LE {
                    bytes.extend_from_slice(b"\xff\xfe");
                    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                } else if encoding == encoding_rs::UTF_16BE {
                    bytes.extend_from_slice(b"\xfe\xff");
                    bytes.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
                } else {
                    let (encoded, _, errors) = encoding.encode(text);
                    assert!(!errors);
                    bytes.extend_from_slice(&encoded);
                }
                bytes
            };
            let source =
                directory.source("table.csv", &encode(&format!("{header}{first}{second}")));
            let request = request(&source, &directory, Mode::Lines, 1);
            assert_eq!(request.data_lines, 2);
            assert_eq!(run(request, |_| {}).unwrap().files, 2);
            assert!(!source.exists());
            for (index, row) in [(20, first), (21, second)] {
                let path = directory.0.join(format!("结果-{index}.csv"));
                assert_eq!(fs::read(path).unwrap(), encode(&format!("{header}{row}")));
            }
        }
    }

    #[test]
    fn splits_one_million_rows_by_both_modes() {
        for (mode, amount, parts, bytes_per_part) in [
            (Mode::Parts, 5, 5, 400_000),
            (Mode::Lines, 250_000, 4, 500_000),
        ] {
            let directory = TestDirectory::new();
            let source = directory.source("table.txt", b"");
            let mut writer = BufWriter::new(fs::File::create(&source).unwrap());
            for _ in 0..1_000_000 {
                writer.write_all(b"x\n").unwrap();
            }
            writer.flush().unwrap();
            drop(writer);
            let request = request(&source, &directory, mode, amount);

            let result = run(request, |_| {}).unwrap();

            assert_eq!(result.files, parts);
            assert!(!source.exists());
            for index in 20..20 + parts {
                let path = directory.0.join(format!("结果-{index}.txt"));
                assert_eq!(fs::metadata(path).unwrap().len(), bytes_per_part);
            }
        }
    }

    #[test]
    fn leaves_a_short_final_file_for_row_limits() {
        let directory = TestDirectory::new();
        let source = directory.source("table.txt", b"a\tb\n1\t2\n3\t4");
        let request = request(&source, &directory, Mode::Lines, 2);

        let result = run(request, |_| {}).unwrap();

        assert_eq!(result.files, 2);
        assert_eq!(
            fs::read(directory.0.join("结果-20.txt")).unwrap(),
            b"a\tb\n1\t2\n"
        );
        assert_eq!(fs::read(directory.0.join("结果-21.txt")).unwrap(), b"3\t4");
    }

    #[test]
    fn preserves_source_and_rolls_back_on_name_collision() {
        let directory = TestDirectory::new();
        let source = directory.source("table.txt", b"one\ntwo\n");
        let existing = directory.source("结果-21.txt", b"keep");
        let request = request(&source, &directory, Mode::Lines, 1);

        let error = run(request, |_| {}).unwrap_err();

        assert!(error.contains("已存在"));
        assert_eq!(fs::read(&source).unwrap(), b"one\ntwo\n");
        assert!(!directory.0.join("结果-20.txt").exists());
        assert_eq!(fs::read(existing).unwrap(), b"keep");
    }

    #[test]
    fn retains_source_if_it_changes_after_inspection() {
        let directory = TestDirectory::new();
        let source = directory.source("table.txt", b"one\ntwo\n");
        let request = request(&source, &directory, Mode::Parts, 2);
        fs::write(&source, b"one\ntwo\nthree\n").unwrap();

        assert!(run(request, |_| {}).unwrap_err().contains("发生变化"));
        assert!(source.exists());
        assert!(!directory.0.join("结果-20.txt").exists());
    }

    #[test]
    fn splits_xlsx_across_worksheets_with_values_and_number_formats() {
        let directory = TestDirectory::new();
        let source = directory.0.join("table.xlsx");
        let mut workbook = Workbook::new();
        let first = workbook.add_worksheet().set_name("销售").unwrap();
        first.write_string(0, 0, "金额").unwrap();
        first
            .write_number_with_format(2, 2, 0.25, &Format::new().set_num_format("0.00%"))
            .unwrap();
        let second = workbook.add_worksheet().set_name("库存").unwrap();
        second.write_string(0, 0, "库存数量").unwrap();
        second
            .write_formula(1, 0, Formula::new("=2+3").set_result("5"))
            .unwrap();
        second.write_boolean(2, 0, true).unwrap();
        second.write_string(3, 0, "商品").unwrap();
        workbook
            .add_worksheet()
            .set_name("表头示例")
            .unwrap()
            .write_string(0, 0, "示例")
            .unwrap();
        workbook.save(&source).unwrap();
        let request = request(&source, &directory, Mode::Parts, 2);
        assert_eq!(request.data_lines, 4);

        let result = run(request, |_| {}).unwrap();

        assert_eq!(result.files, 2);
        assert!(result.deletion_error.is_none());
        assert!(!source.exists());
        let mut first_part: Xlsx<_> = open_workbook(directory.0.join("结果-20.xlsx")).unwrap();
        assert_eq!(first_part.sheet_names(), ["销售", "库存"]);
        let sales = first_part.worksheet_range("销售").unwrap();
        assert_eq!(sales.get_value((0, 0)), Some(&Data::String("金额".into())));
        assert_eq!(sales.get_value((1, 2)), Some(&Data::Float(0.25)));
        let styles = first_part.worksheet_style("销售").unwrap();
        let number_format = styles.get((1, 2)).unwrap().number_format.as_ref().unwrap();
        assert_eq!(number_format.format_code, "0.00%");
        assert_eq!(
            first_part
                .worksheet_range("库存")
                .unwrap()
                .get_value((1, 0)),
            Some(&Data::Float(5.0))
        );
        assert!(first_part.worksheet_formula("库存").unwrap().is_empty());

        let mut second_part: Xlsx<_> = open_workbook(directory.0.join("结果-21.xlsx")).unwrap();
        assert_eq!(second_part.sheet_names(), ["库存", "表头示例"]);
        let stock = second_part.worksheet_range("库存").unwrap();
        assert_eq!(
            stock.get_value((0, 0)),
            Some(&Data::String("库存数量".into()))
        );
        assert_eq!(stock.get_value((1, 0)), Some(&Data::Bool(true)));
        assert_eq!(stock.get_value((2, 0)), Some(&Data::String("商品".into())));
        assert_eq!(
            second_part
                .worksheet_range("表头示例")
                .unwrap()
                .get_value((0, 0)),
            Some(&Data::String("示例".into()))
        );
    }
}
