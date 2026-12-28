"""Preflight verification paths and publish only completed files."""
from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
import os
from pathlib import Path
import tempfile
from typing import Iterable, Iterator
from zipfile import BadZipFile, ZipFile

# None of the XLSX/JSON(L) writers emits a lone NUL. A writer producing
# zero cases must open and truncate its reservation just like any other run.
_UNWRITTEN = b"\0"


def _check_replaceable(path: Path) -> None:
    """On Windows a readable destination may still deny an atomic replacement."""
    if os.name != "nt":
        return
    import _winapi
    import stat

    if path.stat().st_file_attributes & stat.FILE_ATTRIBUTE_READONLY:
        raise PermissionError(f"输出文件是只读文件：{path}")
    # OPEN_EXISTING, DELETE access, share read/write/delete. No write, truncate
    # or delete-on-close request. Release the probe immediately.
    try:
        handle = _winapi.CreateFile(str(path), 0x00010000, 1 | 2 | 4, 0, _winapi.OPEN_EXISTING, 0, 0)
    except OSError as exc:
        raise OSError(f"输出文件被占用或无法替换：{path} ({exc})") from exc
    _winapi.CloseHandle(handle)


@dataclass(frozen=True)
class _Location:
    path: Path
    resolved: Path
    identity: tuple[int, int] | None
    version: tuple[int, int] | None
    digest: bytes | None = None

    @classmethod
    def inspect(cls, path: Path, *, contents: bool = False):
        try:
            info = path.stat()
        except FileNotFoundError:
            return cls(path, path.resolve(), None, None)
        location = cls(path, path.resolve(), (info.st_dev, info.st_ino), (info.st_size, info.st_mtime_ns))
        if not contents:
            return location
        digest = hashlib.sha256()
        with path.open("rb") as stream:
            if not os.path.samestat(info, os.fstat(stream.fileno())):
                raise ValueError(f"读取时文件已被替换：{path}")
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        if location != cls.inspect(path):
            raise ValueError(f"读取时文件已改变：{path}")
        return cls(path, location.resolved, location.identity, location.version, digest.digest())

    def verify(self, path: Path | None = None):
        # A published file must be the staged file itself at its new location.
        current = self.inspect(path or self.path, contents=True)
        if path is None:
            same = self == current
        else:
            same = (self.identity, self.version, self.digest) == (current.identity, current.version, current.digest)
        if not same:
            raise ValueError(f"文件版本不符或本轮输出缺失：{current.path}")

    def require_separate(self, other: _Location):
        if (self.resolved.is_relative_to(other.resolved)
                or other.resolved.is_relative_to(self.resolved)
                or (self.identity is not None and self.identity == other.identity)):
            raise ValueError(f"路径冲突，请分开输入、输出及报告：{self.path} / {other.path}")


def check_paths(inputs: Iterable[Path], outputs: Iterable[Path]) -> None:
    """Read-only inputs may repeat. Outputs must be separate from all other paths."""
    protected = [_Location.inspect(p) for p in inputs]
    for path in outputs:
        output = _Location.inspect(path)
        for other in protected:
            output.require_separate(other)
        protected.append(output)


def check_workbook(path: Path) -> None:
    """Check the package produced by the writer, without loading the sheet grids."""
    try:
        with ZipFile(path) as book:
            for part in ("[Content_Types].xml", "xl/workbook.xml"):
                if not book.getinfo(part).file_size:
                    raise ValueError(f"工作簿部件为空：{path} / {part}")
    except (BadZipFile, KeyError) as exc:
        raise ValueError(f"本轮未生成有效的 XLSX：{path}") from exc


class FileOutputs:
    """Approve destinations before computing, then publish just this run's files."""

    def __init__(self, inputs: list[Path], outputs: list[Path]):
        check_paths(inputs, outputs)
        self.inputs = {p: _Location.inspect(p, contents=True) for p in dict.fromkeys(inputs)}
        self.expected = {}
        self.stages: dict[Path, Path] = {}
        self.ready: dict[Path, _Location] = {}
        for path in outputs:
            if path.is_symlink() or (path.exists() and not path.is_file()):
                raise ValueError(f"请为输出选择普通文件：{path}")
            self.expected[path] = _Location.inspect(path, contents=True)
            if self.expected[path].identity is not None:
                _check_replaceable(path)

    def protect_input(self, path: Path) -> None:
        """A map can name one more workbook after its own version is pinned."""
        if path not in self.inputs:
            check_paths([path], self.expected)
            self.inputs[path] = _Location.inspect(path, contents=True)

    def record(self, dest: Path, stage: Path | None = None, *, source: Path | None = None,
               allow_empty: bool = False) -> bytes:
        """Seal a closed file and return its digest for comparison with the producer."""
        if dest not in self.expected or dest in self.ready:
            raise ValueError(f"本轮输出未声明或重复：{dest}")
        path = stage if stage is not None else self.stages[dest]
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"本轮缺少输出：{dest}")
        result = _Location.inspect(path, contents=True)
        if dest in self.stages and result.digest == hashlib.sha256(_UNWRITTEN).digest():
            raise ValueError(f"本轮未写入输出：{dest}")
        if result.version is None or result.digest is None or (not allow_empty and result.version[0] == 0):
            raise ValueError(f"本轮输出为空：{dest}")
        if source is not None and result.digest != self.inputs[source].digest:
            raise ValueError(f"演练副本与原样本不一致：{source}")
        self.ready[dest] = result
        return result.digest

    def publish(self, stages: dict[Path, Path] | None = None, *, skipped: Iterable[Path] = (),
                receipt: Path | None = None):
        for dest, stage in (stages or {}).items():
            self.record(dest, stage)
        omitted = set(skipped)
        if omitted & self.ready.keys() or omitted | self.ready.keys() != self.expected.keys():
            raise ValueError("本轮输出清单不完整或与跳过清单冲突")
        order = [dest for dest in self.ready if dest != receipt]
        if receipt is not None:
            if receipt not in self.ready:
                raise ValueError(f"本轮缺少汇总回执：{receipt}")
            order.append(receipt)
        check_paths(self.inputs, [*self.expected, *(s.path for s in self.ready.values())])
        for original in self.inputs.values():
            original.verify()
        for result in self.ready.values():
            result.verify()
        for dest, expected in self.expected.items():
            expected.verify()
            if expected.identity is not None:
                _check_replaceable(dest)

        # Renames are atomic per file only. Never report a partial group as success.
        try:
            for dest in order:
                if dest == receipt:
                    # Do not install a passing summary over a partial or changed set.
                    for earlier, published in self.ready.items():
                        if earlier != receipt:
                            published.verify(earlier)
                result = self.ready[dest]
                dest.parent.mkdir(parents=True, exist_ok=True)
                result.verify()
                self.expected[dest].verify()
                if self.expected[dest].identity is not None:
                    result.path.replace(dest)
                elif os.name == "nt":
                    result.path.rename(dest)  # Windows never replaces an existing rename target.
                else:
                    os.link(result.path, dest)
            for original in self.inputs.values():
                original.verify()
            for dest in omitted:
                self.expected[dest].verify()
            for dest, result in self.ready.items():
                result.verify(dest)
        except (OSError, ValueError) as exc:
            raise ValueError(f"本轮发布未通过核验，部分文件可能已经更新，整组结果不可用于验收：{exc}") from exc


@contextmanager
def staged_files(
    inputs: list[Path], outputs: list[Path], *, create_only: tuple[Path, ...] = ()
) -> Iterator[FileOutputs]:
    """Write sibling stages and publish one file at a time after generation succeeds."""
    selected = FileOutputs(inputs, outputs)
    for path in create_only:
        if selected.expected[path].identity is not None:
            raise FileExistsError(f"已有文件，停止生成：{path}")
    try:
        for path in outputs:
            path.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(
                prefix=".cellan-", suffix=path.suffix, dir=path.parent, delete=False
            ) as stage:
                selected.stages[path] = Path(stage.name)
                stage.write(_UNWRITTEN)
        yield selected
        selected.publish()
    finally:
        for stage in selected.stages.values():
            stage.unlink(missing_ok=True)
