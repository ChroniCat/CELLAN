"""Deterministic GUI workload and read-only primary display metadata for Windows."""
from pathlib import Path
import sys
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

_SHEET_NS = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
_PACKAGE_NS = "http://schemas.openxmlformats.org/package/2006"
_REL_NS = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
_MIME = "application/vnd.openxmlformats-officedocument.spreadsheetml"
_PARTS = {
    "[Content_Types].xml": (
        f'<Types xmlns="{_PACKAGE_NS}/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        f'<Override PartName="/xl/workbook.xml" ContentType="{_MIME}.sheet.main+xml"/>'
        f'<Override PartName="/xl/worksheets/sheet1.xml" ContentType="{_MIME}.worksheet+xml"/></Types>'
    ),
    "_rels/.rels": (
        f'<Relationships xmlns="{_PACKAGE_NS}/relationships">'
        f'<Relationship Id="rId1" Type="{_REL_NS}/officeDocument" Target="xl/workbook.xml"/></Relationships>'
    ),
    "xl/workbook.xml": (
        f'<workbook xmlns="{_SHEET_NS}" xmlns:r="{_REL_NS}">'
        '<sheets><sheet name="Bench" sheetId="1" r:id="rId1"/></sheets></workbook>'
    ),
    "xl/_rels/workbook.xml.rels": (
        f'<Relationships xmlns="{_PACKAGE_NS}/relationships">'
        f'<Relationship Id="rId1" Type="{_REL_NS}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>'
    ),
}


def _part(name):
    info = ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
    info.compress_type = ZIP_DEFLATED
    info.create_system = 0
    return info


def create_fixture(path: Path, rows: int) -> None:
    """Stream numeric cells A1:T{rows} into a new workbook without using Office."""
    if type(rows) is not int or not 1 <= rows <= 1_048_576:
        raise ValueError("rows must be an integer in 1..1048576")
    with ZipFile(path, "x") as archive:
        for name, xml in _PARTS.items():
            archive.writestr(_part(name), xml)
        with archive.open(_part("xl/worksheets/sheet1.xml"), "w") as sheet:
            sheet.write((f'<worksheet xmlns="{_SHEET_NS}"><dimension ref="A1:T{rows}"/>'
                         '<sheetData>').encode("ascii"))
            for row in range(1, rows + 1):
                start = (row - 1) * 20 + 1
                cells = "".join(f'<c r="{col}{row}"><v>{value}</v></c>'
                                for value, col in enumerate("ABCDEFGHIJKLMNOPQRST", start))
                sheet.write(f'<row r="{row}">{cells}</row>'.encode("ascii"))
            sheet.write(b"</sheetData></worksheet>")


def display_environment() -> dict:
    """Read the active primary display mode without exposing the device ID or registry key."""
    if sys.platform != "win32":
        raise OSError("Desktop benchmarks require Windows")
    import ctypes as ct
    from ctypes.wintypes import BOOL, DWORD, LPCWSTR, WCHAR, WORD

    class DisplayDevice(ct.Structure):
        _fields_ = [("cb", DWORD), ("name", WCHAR * 32), ("adapter", WCHAR * 128),
                    ("flags", DWORD), ("unused_id_and_key", WCHAR * 256)]

    class DevMode(ct.Structure):
        # DEVMODEW uses the 16-byte display/printer union before dmColor.
        _fields_ = [("name", WCHAR * 32), ("spec", WORD), ("driver", WORD), ("size", WORD),
                    ("extra", WORD), ("fields", DWORD), ("display_union", DWORD * 4),
                    ("printer_fields", WORD * 5), ("form", WCHAR * 32), ("log_pixels", WORD),
                    ("bits", DWORD), ("width", DWORD), ("height", DWORD), ("flags", DWORD),
                    ("frequency", DWORD), ("remaining", DWORD * 8)]

    user = ct.WinDLL("user32", use_last_error=True)
    devices = user.EnumDisplayDevicesW
    devices.argtypes = [LPCWSTR, DWORD, ct.POINTER(DisplayDevice), DWORD]
    devices.restype = BOOL
    settings = user.EnumDisplaySettingsW
    settings.argtypes = [LPCWSTR, DWORD, ct.POINTER(DevMode)]
    settings.restype = BOOL
    device = DisplayDevice(cb=ct.sizeof(DisplayDevice))
    index = 0
    while devices(None, index, ct.byref(device), 0):
        if device.flags & 4:  # DISPLAY_DEVICE_PRIMARY_DEVICE
            break
        index += 1
    else:
        raise OSError("No primary Windows display")
    mode = DevMode(size=ct.sizeof(DevMode))
    if not settings(device.name, 0xFFFFFFFF, ct.byref(mode)):  # ENUM_CURRENT_SETTINGS
        raise OSError("Cannot read primary display mode")
    # An unaware process sees virtualized 96 DPI. Scope awareness to this thread and call.
    awareness = user.SetThreadDpiAwarenessContext
    awareness.argtypes = [ct.c_void_p]
    awareness.restype = ct.c_void_p
    previous = awareness(-2)  # DPI_AWARENESS_CONTEXT_SYSTEM_AWARE
    if not previous:
        raise ct.WinError(ct.get_last_error())
    try:
        dpi = user.GetDpiForSystem()
    finally:
        if not awareness(previous):
            raise ct.WinError(ct.get_last_error())
    if not (device.adapter and mode.width and mode.height and dpi):
        raise OSError("Incomplete Windows display metadata")
    # Windows reports 0 or 1 when the default refresh rate is unspecified.
    return dict(adapter=device.adapter, width_px=mode.width, height_px=mode.height,
                refresh_hz=mode.frequency if mode.frequency > 1 else None, dpi=dpi)


def run_window(execute, exe, scratch, env, rows):
    """Run only the synthetic workbook in a fresh, isolated GUI process."""
    import json
    root = Path(scratch)
    profile = root / "profile"
    profile.mkdir()
    (root / "desktop-probe").touch(exist_ok=False)
    source = root / "bench.xlsx"
    create_fixture(source, rows)
    env.update(LOCALAPPDATA=str(profile), APPDATA=str(profile), SC_NO_CLOSE_PROMPT="1",
               SC_NO_OPEN_DIALOG="1", SC_AUTO_SHARE="0", SC_INSTANCE_PORT="0", SC_UPDATE_URL="off",
               SC_WIN_W="1200", SC_WIN_H="760", SC_DESKTOP_BENCH_ROWS=str(rows))
    output = execute([exe, "--renderer=glow", str(source)], env=env, timeout=90)
    path = root / "desktop.json"
    if not path.is_file():
        raise RuntimeError(f"Desktop probe exited without a result. Check the Windows desktop and Glow. {output[-300:]}")
    record = json.loads(path.read_text(encoding="utf-8"))
    if "error" in record:
        raise RuntimeError(f'Desktop validation failed: {record["error"]}')
    return statistics_for_window(record["metrics"], rows)


def statistics_for_window(data, rows):
    from scenarios import valid_number
    if data["rows"] != rows or data["columns"] != 20:
        raise ValueError("Unexpected desktop fixture")
    for key in ("first_swap_ms", "grid_ready_ms", "editable_ms", "width_points", "height_points",
                "pixels_per_point", "final_scroll_y"):
        if not valid_number(data.get(key)) or data[key] == 0:
            raise ValueError(f"Invalid desktop measurement: {key}")
    if type(data.get("changed_grid_pixels")) is not int or data["changed_grid_pixels"] < 100:
        raise ValueError("Missing visual confirmation of grid movement")
    if type(data.get("smooth_scroll")) is not bool or type(data.get("wheel_lines")) is not int:
        raise ValueError("Missing scroll configuration")
    if not data["first_swap_ms"] <= data["grid_ready_ms"] < data["editable_ms"]:
        raise ValueError("Inconsistent startup events")
    for action, expected in (("text", 24), ("commit", 24), ("wheel", 120)):
        samples = data[f"{action}_samples_ms"]
        if (not isinstance(samples, list) or len(samples) != expected
                or not all(valid_number(x) and x > 0 for x in samples)):
            raise ValueError(f"Incomplete or invalid {action} samples")
        values = sorted(samples)
        for p in (50, 95, 99):
            data[f"{action}_p{p}_ms"] = values[(len(values) * p - 1) // 100]
        data[f"{action}_max_ms"] = max(values)
        for threshold in (50, 100, 500):
            data[f"{action}_over_{threshold}ms_count"] = sum(t > threshold for t in values)
    return data


def check_window(result, records):
    """Keep the physical display and the actual egui window comparable across every round."""
    env = result["environment"]
    for data in records.values():
        geometry = {key: data[key] for key in ("width_points", "height_points", "pixels_per_point",
                                               "wheel_lines", "smooth_scroll")}
        if env.setdefault("window", geometry) != geometry or display_environment() != env["display"]:
            raise ValueError("Display, DPI, window size or wheel settings changed during measurement")
