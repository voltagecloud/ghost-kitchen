"""Render a user-selected PDF or Excel workbook from stdin as text."""
import io
import json
import os
import resource
import sys
import zipfile


def write_row(cells):
    if cells:
        print(json.dumps(cells, default=str, ensure_ascii=False))


def read_xlsx(data):
    from openpyxl import load_workbook

    with zipfile.ZipFile(data) as archive:
        members = archive.infolist()
        if len(members) > 2048 or sum(member.file_size for member in members) > 64 * 1024 * 1024:
            sys.exit("Workbook expands beyond the document limits.")

    workbook = load_workbook(data, read_only=True, keep_links=False)
    try:
        for sheet in workbook.worksheets:
            print("Sheet " + json.dumps(sheet.title, ensure_ascii=False))
            # Some exporters provide an inaccurate used range. Read actual rows.
            sheet.reset_dimensions()
            for row in sheet.iter_rows():
                write_row({cell.coordinate: cell.value for cell in row if cell.value is not None})
    finally:
        workbook.close()


def read_xls(data):
    import xlrd
    from xlrd.compdoc import SIGNATURE
    from openpyxl.utils.cell import get_column_letter

    # The Debian 12 xlrd can also parse OOXML. Send only legacy Excel here.
    if not data.startswith(SIGNATURE):
        sys.exit("Expected an Excel 97–2003 workbook.")
    workbook = xlrd.open_workbook(file_contents=data, on_demand=True, ragged_rows=True, logfile=sys.stderr)
    try:
        for name in workbook.sheet_names():
            print("Sheet " + json.dumps(name, ensure_ascii=False))
            sheet = workbook.sheet_by_name(name)
            for row_number in range(sheet.nrows):
                cells = {}
                for column, cell in enumerate(sheet.row(row_number), start=1):
                    if cell.ctype in (xlrd.XL_CELL_EMPTY, xlrd.XL_CELL_BLANK):
                        continue
                    value = cell.value
                    if cell.ctype == xlrd.XL_CELL_DATE:
                        value = xlrd.xldate_as_datetime(value, workbook.datemode)
                    elif cell.ctype == xlrd.XL_CELL_BOOLEAN:
                        value = bool(value)
                    elif cell.ctype == xlrd.XL_CELL_ERROR:
                        value = xlrd.error_text_from_code.get(value, "#ERROR!")
                    cells[f"{get_column_letter(column)}{row_number + 1}"] = value
                write_row(cells)
            workbook.unload_sheet(name)
    finally:
        workbook.release_resources()


def main():
    # These limits apply to both Python and the Poppler process that replaces it.
    resource.setrlimit(resource.RLIMIT_AS, (256 * 1024 * 1024,) * 2)
    resource.setrlimit(resource.RLIMIT_CPU, (10, 10))
    kind = sys.argv[1]
    if kind == ".pdf":
        os.execv("/usr/bin/pdftotext", ["pdftotext", "-layout", "-enc", "UTF-8", "-", "-"])
    if kind == ".xls":
        read_xls(sys.stdin.buffer.read())
    elif kind in (".xlsx", ".xlsm"):
        read_xlsx(io.BytesIO(sys.stdin.buffer.read()))
    else:
        sys.exit("Unsupported document type.")


if __name__ == "__main__":
    main()
