"""Preflight verification paths and publish only completed files."""
from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import os
from pathlib import Path
import tempfile
from typing import Iterable, Iterator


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

    @classmethod
    def inspect(cls, path: Path):
        try:
            info = path.stat()
            identity = (info.st_dev, info.st_ino)
            version = (info.st_size, info.st_mtime_ns)
        except FileNotFoundError:
            identity = None
            version = None
        return cls(path, path.resolve(), identity, version)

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


class FileOutputs:
    """Approve destinations before computing, then publish just this run's files."""

    def __init__(self, inputs: list[Path], outputs: list[Path]):
        check_paths(inputs, outputs)
        self.inputs = inputs
        self.expected = {}
        for path in outputs:
            if path.is_symlink() or (path.exists() and not path.is_file()):
                raise ValueError(f"请为输出选择普通文件：{path}")
            self.expected[path] = _Location.inspect(path)
            if self.expected[path].identity is not None:
                _check_replaceable(path)

    def publish(self, stages: dict[Path, Path]):
        # Recheck the full list after the run, before publishing even the first file.
        check_paths(self.inputs, self.expected)
        for dest, expected in self.expected.items():
            if expected != _Location.inspect(dest):
                raise ValueError(f"输出路径已改变，已停止写入：{dest}")
            if expected.identity is not None:
                _check_replaceable(dest)
        for dest, stage in stages.items():
            if dest not in self.expected or not stage.is_file():
                raise ValueError(f"本轮缺少输出：{dest}")
        for dest, stage in stages.items():
            dest.parent.mkdir(parents=True, exist_ok=True)
            if self.expected[dest].identity is not None:
                stage.replace(dest)
            elif os.name == "nt":
                stage.rename(dest)  # Windows never replaces an existing rename target.
            else:
                os.link(stage, dest)


@contextmanager
def staged_files(
    inputs: list[Path], outputs: list[Path], *, create_only: tuple[Path, ...] = ()
) -> Iterator[dict[Path, Path]]:
    """Write sibling stages and publish one file at a time after generation succeeds."""
    selected = FileOutputs(inputs, outputs)
    for path in create_only:
        if selected.expected[path].identity is not None:
            raise FileExistsError(f"已有文件，停止生成：{path}")
    stages = {}
    try:
        for path in outputs:
            path.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(
                prefix=".cellan-", suffix=path.suffix, dir=path.parent, delete=False
            ) as stage:
                stages[path] = Path(stage.name)
        yield stages
        selected.publish(stages)
    finally:
        for stage in stages.values():
            stage.unlink(missing_ok=True)
