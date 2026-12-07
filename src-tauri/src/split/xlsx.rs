use super::{OutputFiles, SOURCE_CHANGED, SplitPlan, write_error};
use calamine::{DataRef, Reader, SheetType, Xlsx, XlsxError};
use rust_xlsxwriter::{Format, Workbook, Worksheet, XlsxError as WriteError};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};

const MAX_ROWS: u32 = 1_048_576;
const MAX_COLUMNS: u32 = 16_384;

pub(super) fn count_rows(file: File) -> Result<(u64, u64), String> {
    let mut workbook = Xlsx::new(BufReader::new(file)).map_err(read_xlsx_error)?;
    let mut total = 0;
    let mut headers = 0;
    for name in worksheet_names(&workbook) {
        let mut reader = workbook
            .worksheet_cells_reader(&name)
            .map_err(read_xlsx_error)?;
        let mut previous_row = None;
        while let Some(cell) = reader
            .next_cell_with_formula_metadata()
            .map_err(read_xlsx_error)?
        {
            if cell.value == DataRef::Empty {
                if cell.formula.is_some() {
                    return Err(format!(
                        "工作表「{name}」有公式缺少已保存的计算结果，请在表格软件中重新计算并保存后再分割"
                    ));
                }
                continue;
            }
            validate_position(cell.pos)?;
            if previous_row != Some(cell.pos.0) {
                headers += u64::from(previous_row.is_none());
                total += 1;
                previous_row = Some(cell.pos.0);
            }
        }
    }
    Ok((total, headers))
}

pub(super) fn write_parts(
    file: File,
    plan: &SplitPlan,
    outputs: &mut OutputFiles<'_>,
    mut report_row: impl FnMut(),
) -> Result<(), String> {
    let mut source = Xlsx::new(BufReader::new(file)).map_err(read_xlsx_error)?;
    let date_offset = if source.has_1904_epoch() { 1462.0 } else { 0.0 };
    let mut output = Workbook::new();
    let mut part = 0;
    let mut rows_in_part = 0;
    for name in worksheet_names(&source) {
        let mut reader = source
            .worksheet_cells_reader(&name)
            .map_err(read_xlsx_error)?;
        let number_formats: Vec<_> = reader
            .styles()
            .iter()
            .map(|style| {
                style
                    .number_format
                    .as_ref()
                    .map(|format| Format::new().set_num_format(&format.format_code))
            })
            .collect();
        let mut previous_row = None;
        let mut header_row = None;
        let mut header = Vec::new();
        let mut sheet_index = None;
        let mut output_row = 0;
        while let Some((cell, style_id)) =
            reader.next_cell_with_style_id().map_err(read_xlsx_error)?
        {
            let value = cell.get_value();
            if *value == DataRef::Empty {
                continue;
            }
            let (row, column) = cell.get_position();
            validate_position((row, column))?;
            if *header_row.get_or_insert(row) == row {
                header.push((column as u16, value.clone(), style_id));
                continue;
            }
            if previous_row != Some(row) {
                if rows_in_part == plan.rows(part) {
                    save_part(&mut output, outputs.create(part)?)?;
                    part += 1;
                    if part == plan.parts {
                        return Err(SOURCE_CHANGED.into());
                    }
                    output = Workbook::new();
                    rows_in_part = 0;
                    sheet_index = None;
                }
                if sheet_index.is_none() {
                    sheet_index = Some(output.worksheets().len());
                    add_sheet(&mut output, &name, &header, &number_formats, date_offset)
                        .map_err(write_xlsx_error)?;
                    output_row = 1;
                } else {
                    output_row += 1;
                }
                previous_row = Some(row);
                rows_in_part += 1;
                report_row();
            }
            let sheet = output
                .worksheet_from_index(sheet_index.expect("a row has a worksheet"))
                .map_err(write_xlsx_error)?;
            let format = number_formats.get(style_id).and_then(Option::as_ref);
            write_cell(sheet, output_row, column as u16, value, format, date_offset)
                .map_err(write_xlsx_error)?;
        }
        if sheet_index.is_none() && !header.is_empty() {
            add_sheet(&mut output, &name, &header, &number_formats, date_offset)
                .map_err(write_xlsx_error)?;
        }
    }
    if part + 1 != plan.parts || rows_in_part != plan.rows(part) {
        return Err(SOURCE_CHANGED.into());
    }
    save_part(&mut output, outputs.create(part)?)
}

fn add_sheet(
    workbook: &mut Workbook,
    name: &str,
    header: &[(u16, DataRef<'_>, usize)],
    formats: &[Option<Format>],
    date_offset: f64,
) -> Result<(), WriteError> {
    let sheet = workbook
        .add_worksheet_with_constant_memory()?
        .set_name(name)?;
    for (column, value, style_id) in header {
        let format = formats.get(*style_id).and_then(Option::as_ref);
        write_cell(sheet, 0, *column, value, format, date_offset)?;
    }
    Ok(())
}

fn worksheet_names(workbook: &Xlsx<BufReader<File>>) -> Vec<String> {
    workbook
        .sheets_metadata()
        .iter()
        .filter(|sheet| sheet.typ == SheetType::WorkSheet)
        .map(|sheet| sheet.name.clone())
        .collect()
}

fn validate_position((row, column): (u32, u32)) -> Result<(), String> {
    if row >= MAX_ROWS || column >= MAX_COLUMNS {
        return Err("工作簿中的单元格超出了 Excel 行列范围".into());
    }
    Ok(())
}

fn save_part(workbook: &mut Workbook, file: File) -> Result<(), String> {
    let mut writer = BufWriter::new(file);
    workbook
        .save_to_writer(&mut writer)
        .map_err(write_xlsx_error)?;
    writer.flush().map_err(write_error)?;
    writer.get_ref().sync_all().map_err(write_error)
}

fn write_cell(
    sheet: &mut Worksheet,
    row: u32,
    column: u16,
    value: &DataRef<'_>,
    format: Option<&Format>,
    date_offset: f64,
) -> Result<(), WriteError> {
    let general = Format::default();
    let number_format = format.unwrap_or(&general);
    match value {
        DataRef::Int(number) => {
            sheet.write_number_with_format(row, column, *number as f64, number_format)?
        }
        DataRef::Float(number) => {
            sheet.write_number_with_format(row, column, *number, number_format)?
        }
        DataRef::String(text) | DataRef::DateTimeIso(text) | DataRef::DurationIso(text) => {
            sheet.write_string(row, column, text)?
        }
        DataRef::SharedString(text) => sheet.write_string(row, column, *text)?,
        DataRef::Bool(value) => sheet.write_boolean(row, column, *value)?,
        DataRef::DateTime(value) => {
            let serial = value.as_f64();
            let fallback = if value.is_duration() {
                Format::new().set_num_format("[h]:mm:ss")
            } else {
                Format::new().set_num_format("yyyy-mm-dd hh:mm:ss")
            };
            let offset = if value.is_duration() {
                0.0
            } else {
                date_offset
            };
            sheet.write_number_with_format(
                row,
                column,
                serial + offset,
                format.unwrap_or(&fallback),
            )?
        }
        DataRef::Error(error) => sheet.write_string(row, column, error.to_string())?,
        DataRef::Empty => return Ok(()),
    };
    Ok(())
}

fn read_xlsx_error(error: XlsxError) -> String {
    format!("无法读取 XLSX 工作簿：{error}")
}

fn write_xlsx_error(error: WriteError) -> String {
    format!("无法保存 XLSX 工作簿：{error}")
}
