"""Stdlib unittest adapter for repository test modules (zero third-party deps).

Provides lightweight stdlib equivalents for fixtures (``tmp_path``,
``tmp_path_factory``, ``monkeypatch``, ``capsys``, module/function fixtures),
``parametrize``, ``skipif``, ``raises``, ``approx``, ``skip`` and ``fail``,
and registers module-level ``test_*`` functions onto a ``unittest.TestCase``
subclass discovered by ``python3 -m unittest discover -s tests -p 'test_*.py'``.
"""

from __future__ import annotations

import contextlib
import inspect
import io
import itertools
import math
import os
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any


class _Sentinel:
    pass


_MISSING = _Sentinel()


class ExcInfo:
    def __init__(self) -> None:
        self.value: BaseException | None = None
        self.type: type[BaseException] | None = None


@contextlib.contextmanager
def raises(expected: type[BaseException] | tuple[type[BaseException], ...], *, match: str | None = None):
    info = ExcInfo()
    try:
        yield info
    except expected as exc:
        info.value = exc
        info.type = type(exc)
        if match is not None and not re.search(match, str(exc)):
            raise AssertionError(f"Regex {match!r} did not match {str(exc)!r}") from exc
    else:
        raise AssertionError(f"Did not raise {expected!r}")


class _Approx:
    def __init__(self, expected: Any, rel: float = 1e-6, abs: float = 1e-12) -> None:
        self.expected = expected
        self.rel = rel
        self.abs = abs

    def _close(self, a: Any, b: Any) -> bool:
        if isinstance(b, dict) and isinstance(a, dict):
            return set(a.keys()) == set(b.keys()) and all(self._close(a[k], b[k]) for k in b)
        if isinstance(b, (list, tuple)) and isinstance(a, (list, tuple)):
            return len(a) == len(b) and all(self._close(x, y) for x, y in zip(a, b))
        if isinstance(a, bool) or isinstance(b, bool):
            return a == b
        if isinstance(a, (int, float)) and isinstance(b, (int, float)):
            if math.isnan(a) or math.isnan(b):
                return False
            return math.isclose(float(a), float(b), rel_tol=self.rel, abs_tol=self.abs)
        return a == b

    def __eq__(self, other: object) -> bool:
        return self._close(other, self.expected)

    def __repr__(self) -> str:
        return f"approx({self.expected!r}, rel={self.rel}, abs={self.abs})"


def approx(expected: Any, rel: float | None = None, abs: float | None = None) -> _Approx:
    return _Approx(
        expected,
        rel=1e-6 if rel is None else rel,
        abs=1e-12 if abs is None else abs,
    )


def skip(reason: str = "") -> None:
    raise unittest.SkipTest(reason)


def fail(msg: str = "") -> None:
    raise AssertionError(msg)


class MonkeyPatch:
    def __init__(self) -> None:
        self._undo: list[Any] = []

    def setattr(self, target: Any, name: str | Any, value: Any = _MISSING, raising: bool = True) -> None:
        if value is _MISSING:
            # dotted target string: "pkg.mod.attr", value=name
            if not isinstance(target, str):
                raise TypeError("setattr(target, name, value) or setattr('mod.attr', value)")
            value = name
            mod_path, _, attr = target.rpartition(".")
            target = __import__(mod_path, fromlist=[attr])
            name = attr
        old = getattr(target, name, _MISSING)
        if old is _MISSING and raising:
            raise AttributeError(f"{target!r} has no attribute {name!r}")
        setattr(target, name, value)
        self._undo.append((self._restore_attr, target, name, old))

    def delattr(self, target: Any, name: str, raising: bool = True) -> None:
        old = getattr(target, name, _MISSING)
        if old is _MISSING:
            if raising:
                raise AttributeError(f"{target!r} has no attribute {name!r}")
            return
        delattr(target, name)
        self._undo.append((self._restore_attr, target, name, old))

    @staticmethod
    def _restore_attr(target: Any, name: str, old: Any) -> None:
        if old is _MISSING:
            if hasattr(target, name):
                delattr(target, name)
        else:
            setattr(target, name, old)

    def setenv(self, name: str, value: str, prepend: str | None = None) -> None:
        old = os.environ.get(name, _MISSING)
        if prepend and isinstance(old, str):
            value = f"{value}{prepend}{old}"
        os.environ[name] = value
        self._undo.append((self._restore_env, name, old))

    def delenv(self, name: str, raising: bool = True) -> None:
        old = os.environ.get(name, _MISSING)
        if old is _MISSING:
            if raising:
                raise KeyError(name)
            return
        del os.environ[name]
        self._undo.append((self._restore_env, name, old))

    @staticmethod
    def _restore_env(name: str, old: Any) -> None:
        if old is _MISSING:
            os.environ.pop(name, None)
        else:
            os.environ[name] = old

    def setitem(self, mapping: Any, name: Any, value: Any) -> None:
        old = mapping.get(name, _MISSING) if name in mapping else _MISSING
        mapping[name] = value
        self._undo.append((self._restore_item, mapping, name, old))

    def delitem(self, mapping: Any, name: Any, raising: bool = True) -> None:
        if name not in mapping:
            if raising:
                raise KeyError(name)
            return
        old = mapping[name]
        del mapping[name]
        self._undo.append((self._restore_item, mapping, name, old))

    @staticmethod
    def _restore_item(mapping: Any, name: Any, old: Any) -> None:
        if old is _MISSING:
            mapping.pop(name, None)
        else:
            mapping[name] = old

    def chdir(self, path: str | os.PathLike[str]) -> None:
        old = os.getcwd()
        os.chdir(path)
        self._undo.append((os.chdir, old))

    def syspath_prepend(self, path: str | os.PathLike[str]) -> None:
        old = list(sys.path)
        sys.path.insert(0, str(path))
        self._undo.append((self._restore_syspath, old))

    @staticmethod
    def _restore_syspath(old: list[str]) -> None:
        sys.path[:] = old

    def undo(self) -> None:
        while self._undo:
            fn, *args = self._undo.pop()
            fn(*args)


class Capsys:
    def __init__(self) -> None:
        self._out = io.StringIO()
        self._err = io.StringIO()
        self._orig_out = sys.stdout
        self._orig_err = sys.stderr
        sys.stdout = self._out
        sys.stderr = self._err

    def readouterr(self) -> SimpleNamespace:
        out = self._out.getvalue()
        err = self._err.getvalue()
        self._out = io.StringIO()
        self._err = io.StringIO()
        sys.stdout = self._out
        sys.stderr = self._err
        return SimpleNamespace(out=out, err=err)

    def close(self) -> None:
        sys.stdout = self._orig_out
        sys.stderr = self._orig_err


class TmpPathFactory:
    def __init__(self) -> None:
        self._root = Path(tempfile.mkdtemp(prefix="lf-unit-factory-")).resolve()

    def mktemp(self, basename: str) -> Path:
        safe = re.sub(r"[^A-Za-z0-9._-]+", "_", basename).strip("_") or "tmp"
        path = Path(tempfile.mkdtemp(prefix=f"{safe}-", dir=self._root))
        return path

    def cleanup(self) -> None:
        shutil.rmtree(self._root, ignore_errors=True)


class _Mark:
    @staticmethod
    def skipif(condition: bool, *, reason: str = ""):
        def decorator(fn: Any) -> Any:
            if condition:
                fn._unit_skip = reason or "skipped"
            return fn

        decorator._unit_skip_marker = (bool(condition), reason or "skipped")  # type: ignore[attr-defined]
        return decorator

    @staticmethod
    def parametrize(argnames: str | list[str] | tuple[str, ...], argvalues: Any, ids: Any = None):
        if isinstance(argnames, str):
            names = [n.strip() for n in argnames.split(",") if n.strip()]
        else:
            names = list(argnames)
        values = list(argvalues)

        def decorator(fn: Any) -> Any:
            existing = getattr(fn, "_unit_params", [])
            existing.append((names, values, ids))
            fn._unit_params = existing
            return fn

        return decorator


mark = _Mark()


def fixture(fn: Any = None, *, scope: str = "function", params: list[Any] | None = None, autouse: bool = False):
    def decorator(func: Any) -> Any:
        func._unit_fixture = {"scope": scope, "params": params, "autouse": autouse}
        return func

    if fn is not None:
        return decorator(fn)
    return decorator


def _expand_params(fn: Any, fixtures: dict[str, Any]) -> list[tuple[str, dict[str, Any]]]:
    sig = inspect.signature(fn)
    param_specs: list[tuple[list[str], list[Any], Any]] = list(reversed(getattr(fn, "_unit_params", [])))

    # Also collect parametrized fixtures referenced by fn (directly or transitively).
    seen_fix: list[str] = []
    stack = list(sig.parameters.keys())
    while stack:
        name = stack.pop(0)
        if name in fixtures and name not in seen_fix:
            seen_fix.append(name)
            f_sig = inspect.signature(fixtures[name])
            for dep in f_sig.parameters:
                if dep in fixtures:
                    stack.append(dep)
    for fname in seen_fix:
        meta = fixtures[fname]._unit_fixture
        if meta.get("params") is not None:
            param_specs.append(([f"__fixparam__{fname}"], list(meta["params"]), None))

    if not param_specs:
        return [("", {})]

    per_spec: list[list[tuple[str, dict[str, Any]]]] = []
    for names, values, ids in param_specs:
        entries: list[tuple[str, dict[str, Any]]] = []
        for idx, val in enumerate(values):
            if len(names) == 1:
                mapping = {names[0]: val}
            else:
                mapping = dict(zip(names, val))
            if callable(ids):
                label = str(ids(val))
            elif isinstance(ids, (list, tuple)) and idx < len(ids):
                label = str(ids[idx])
            else:
                label = f"{idx}"
            entries.append((label, mapping))
        per_spec.append(entries)

    combos: list[tuple[str, dict[str, Any]]] = []
    for prod in itertools.product(*per_spec):
        labels = [p[0] for p in prod]
        merged: dict[str, Any] = {}
        for _, m in prod:
            merged.update(m)
        combos.append(("-".join(labels), merged))
    return combos


def register(module_globals: dict[str, Any], class_name: str | None = None) -> type[unittest.TestCase]:
    """Build a ``unittest.TestCase`` subclass from module-level ``test_*`` functions."""
    mod_name = module_globals.get("__name__", "Tests")
    if class_name is None:
        base = mod_name.rsplit(".", 1)[-1]
        class_name = "".join(part.capitalize() for part in base.split("_")) or "ModuleTests"

    fixtures: dict[str, Any] = {
        name: obj
        for name, obj in module_globals.items()
        if callable(obj) and hasattr(obj, "_unit_fixture")
    }

    mod_skip: str | None = None
    pm = module_globals.get("pytestmark")
    if pm is not None:
        markers = pm if isinstance(pm, (list, tuple)) else [pm]
        for m in markers:
            info = getattr(m, "_unit_skip_marker", None)
            if info and info[0]:
                mod_skip = info[1]
                break

    mod_cache: dict[str, Any] = {}
    mod_teardowns: list[Any] = []
    mod_factory: list[TmpPathFactory] = []

    def _get_factory() -> TmpPathFactory:
        if not mod_factory:
            mod_factory.append(TmpPathFactory())
        return mod_factory[0]

    def _resolve(
        name: str,
        explicit: dict[str, Any],
        local_cache: dict[str, Any],
        local_teardowns: list[Any],
    ) -> Any:
        if name in explicit:
            return explicit[name]
        if name in local_cache:
            return local_cache[name]
        pkey = f"__fixparam__{name}"
        mod_key = f"{name}::{explicit[pkey]!r}" if pkey in explicit else name
        if mod_key in mod_cache:
            return mod_cache[mod_key]
        if name == "tmp_path":
            d = Path(tempfile.mkdtemp(prefix="lf-unit-")).resolve()
            local_teardowns.append(lambda p=d: shutil.rmtree(p, ignore_errors=True))
            local_cache[name] = d
            return d
        if name == "tmp_path_factory":
            return _get_factory()
        if name == "monkeypatch":
            mp = MonkeyPatch()
            local_teardowns.append(mp.undo)
            local_cache[name] = mp
            return mp
        if name == "capsys":
            cap = Capsys()
            local_teardowns.append(cap.close)
            local_cache[name] = cap
            return cap
        if name in fixtures:
            f = fixtures[name]
            meta = f._unit_fixture
            scope = meta.get("scope", "function")
            sig = inspect.signature(f)
            f_kwargs: dict[str, Any] = {}
            for dep in sig.parameters:
                if dep == "request":
                    f_kwargs[dep] = SimpleNamespace(param=explicit.get(f"__fixparam__{name}"))
                else:
                    f_kwargs[dep] = _resolve(dep, explicit, local_cache, local_teardowns)
            if inspect.isgeneratorfunction(f):
                gen = f(**f_kwargs)
                val = next(gen)

                def _close_gen(g=gen) -> None:
                    try:
                        next(g)
                    except StopIteration:
                        pass

                teardown_target = mod_teardowns if scope == "module" else local_teardowns
                teardown_target.append(_close_gen)
            else:
                val = f(**f_kwargs)
            if scope == "module":
                mod_cache[mod_key] = val
            else:
                local_cache[name] = val
            return val
        raise KeyError(f"Unknown fixture or parameter: {name!r}")

    attrs: dict[str, Any] = {}

    @classmethod
    def tearDownClass(cls) -> None:
        while mod_teardowns:
            mod_teardowns.pop()()
        mod_cache.clear()
        if mod_factory:
            mod_factory.pop().cleanup()

    attrs["tearDownClass"] = tearDownClass

    autouse_fixtures = [
        name for name, f in fixtures.items() if f._unit_fixture.get("autouse")
    ]

    def _run_one(target_fn: Any, sig: inspect.Signature, explicit: dict[str, Any]) -> None:
        local_cache: dict[str, Any] = {}
        local_teardowns: list[Any] = []
        try:
            for af in autouse_fixtures:
                _resolve(af, explicit, local_cache, local_teardowns)
            kwargs = {
                p: _resolve(p, explicit, local_cache, local_teardowns)
                for p in sig.parameters
            }
            target_fn(**kwargs)
        finally:
            while local_teardowns:
                local_teardowns.pop()()

    for name, fn in list(module_globals.items()):
        if not name.startswith("test_") or not callable(fn):
            continue
        skip_reason = mod_skip or getattr(fn, "_unit_skip", None)
        combos = _expand_params(fn, fixtures)

        def _make_method(target_fn=fn, target_combos=combos, target_skip=skip_reason):
            def method(self: unittest.TestCase) -> None:
                if target_skip is not None:
                    raise unittest.SkipTest(target_skip)
                sig = inspect.signature(target_fn)
                if len(target_combos) == 1 and not target_combos[0][0]:
                    _run_one(target_fn, sig, target_combos[0][1])
                else:
                    for label, mapping in target_combos:
                        with self.subTest(case=label):
                            _run_one(target_fn, sig, mapping)

            method.__name__ = target_fn.__name__
            method.__doc__ = target_fn.__doc__
            return method

        attrs[name] = _make_method()

    cls = type(class_name, (unittest.TestCase,), attrs)
    cls.__module__ = mod_name
    module_globals[class_name] = cls
    return cls


# --------------------------------------------------------------------------
# Stdlib YAML subset parser (for GitHub Actions workflow files)
# --------------------------------------------------------------------------


def _strip_yaml_comment(line: str) -> str:
    in_single = False
    in_double = False
    i = 0
    while i < len(line):
        ch = line[i]
        if ch == "'" and not in_double:
            if in_single and i + 1 < len(line) and line[i + 1] == "'":
                i += 2
                continue
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "\\" and in_double:
            i += 2
            continue
        elif ch == "#" and not in_single and not in_double:
            if i == 0 or line[i - 1].isspace():
                return line[:i].rstrip()
        i += 1
    return line.rstrip()


def _split_yaml_key_val(text: str) -> tuple[str, str] | None:
    """Split a YAML mapping entry ``key: val`` outside quotes and brackets."""
    in_single = False
    in_double = False
    depth = 0
    i = 0
    while i < len(text):
        ch = text[i]
        if ch == "'" and not in_double:
            if in_single and i + 1 < len(text) and text[i + 1] == "'":
                i += 2
                continue
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "\\" and in_double:
            i += 2
            continue
        elif not in_single and not in_double:
            if ch in "[{":
                depth += 1
            elif ch in "]}":
                depth = max(0, depth - 1)
            elif ch == ":" and depth == 0:
                if i + 1 == len(text) or text[i + 1].isspace():
                    return text[:i].strip(), text[i + 1 :].strip()
        i += 1
    return None


def _split_flow_items(inner: str) -> list[str]:
    items: list[str] = []
    cur: list[str] = []
    in_single = False
    in_double = False
    depth = 0
    i = 0
    while i < len(inner):
        ch = inner[i]
        if ch == "'" and not in_double:
            cur.append(ch)
            if in_single and i + 1 < len(inner) and inner[i + 1] == "'":
                cur.append(inner[i + 1])
                i += 2
                continue
            in_single = not in_single
        elif ch == '"' and not in_single:
            cur.append(ch)
            in_double = not in_double
        elif ch == "\\" and in_double and i + 1 < len(inner):
            cur.append(ch)
            cur.append(inner[i + 1])
            i += 2
            continue
        elif not in_single and not in_double:
            if ch in "[{":
                depth += 1
                cur.append(ch)
            elif ch in "]}":
                depth = max(0, depth - 1)
                cur.append(ch)
            elif ch == "," and depth == 0:
                piece = "".join(cur).strip()
                if piece:
                    items.append(piece)
                cur = []
            else:
                cur.append(ch)
        else:
            cur.append(ch)
        i += 1
    piece = "".join(cur).strip()
    if piece:
        items.append(piece)
    return items


def _parse_yaml_scalar(raw: str) -> Any:
    s = raw.strip()
    if not s:
        return None
    if len(s) >= 2 and s[0] == "'" and s[-1] == "'":
        return s[1:-1].replace("''", "'")
    if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
        inner = s[1:-1]
        return re.sub(
            r'\\(["\\/bfnrt])',
            lambda m: {
                '"': '"',
                "\\": "\\",
                "/": "/",
                "b": "\b",
                "f": "\f",
                "n": "\n",
                "r": "\r",
                "t": "\t",
            }[m.group(1)],
            inner,
        )
    if s.startswith("[") and s.endswith("]"):
        inner = s[1:-1].strip()
        if not inner:
            return []
        return [_parse_yaml_scalar(item) for item in _split_flow_items(inner)]
    if s.startswith("{") and s.endswith("}"):
        inner = s[1:-1].strip()
        if not inner:
            return {}
        out: dict[Any, Any] = {}
        for item in _split_flow_items(inner):
            kv = _split_yaml_key_val(item)
            if kv is None:
                raise ValueError(f"Invalid YAML flow mapping entry: {item!r}")
            k, v = kv
            out[_parse_yaml_scalar(k)] = _parse_yaml_scalar(v)
        return out
    low = s.lower()
    if low == "true":
        return True
    if low == "false":
        return False
    if low in ("null", "~"):
        return None
    if re.fullmatch(r"-?[0-9]+", s):
        return int(s)
    if re.fullmatch(r"-?[0-9]+\.[0-9]+", s):
        return float(s)
    return s


def parse_yaml(text: str) -> Any:
    """Parse a GitHub Actions-compatible YAML document using Python stdlib only."""
    raw_lines = text.splitlines()
    n = len(raw_lines)

    def _next_meaningful(idx: int) -> int:
        while idx < n:
            stripped = _strip_yaml_comment(raw_lines[idx]).strip()
            if stripped and stripped not in ("---", "..."):
                return idx
            idx += 1
        return n

    def _indent_of(line: str) -> int:
        return len(line) - len(line.lstrip(" "))

    def _parse_block_scalar(idx: int, parent_indent: int, style: str) -> tuple[str, int]:
        folded = style.startswith(">")
        chomp = style[1:] if len(style) > 1 else ""
        # Determine content indentation from the first non-empty line.
        block_lines: list[str] = []
        content_indent: int | None = None
        i = idx
        while i < n:
            line = raw_lines[i]
            if line.strip() == "":
                block_lines.append("")
                i += 1
                continue
            ind = _indent_of(line)
            if ind <= parent_indent:
                break
            if content_indent is None:
                content_indent = ind
            if ind < content_indent:
                break
            block_lines.append(line[content_indent:])
            i += 1
        # Trim trailing empty lines according to chomp mode.
        trailing_newlines = 0
        while block_lines and block_lines[-1] == "":
            block_lines.pop()
            trailing_newlines += 1
        if folded:
            parts: list[str] = []
            for ln in block_lines:
                if ln == "":
                    parts.append("\n")
                else:
                    if parts and not parts[-1].endswith("\n"):
                        parts.append(" ")
                    parts.append(ln)
            body = "".join(parts)
        else:
            body = "\n".join(block_lines)
        if chomp == "-":
            return body, i
        if chomp == "+":
            return body + "\n" * (1 + trailing_newlines if block_lines else trailing_newlines), i
        return (body + "\n") if block_lines else "", i

    def _parse_node(idx: int, min_indent: int) -> tuple[Any, int]:
        idx = _next_meaningful(idx)
        if idx >= n:
            return None, idx
        line = _strip_yaml_comment(raw_lines[idx])
        ind = _indent_of(line)
        if ind < min_indent:
            return None, idx
        content = line[ind:]
        if content == "-" or content.startswith("- "):
            return _parse_seq(idx, ind)
        if _split_yaml_key_val(content) is not None:
            return _parse_map(idx, ind)
        return _parse_yaml_scalar(content), idx + 1

    def _parse_seq(idx: int, seq_indent: int) -> tuple[list[Any], int]:
        items: list[Any] = []
        while True:
            idx = _next_meaningful(idx)
            if idx >= n:
                break
            line = _strip_yaml_comment(raw_lines[idx])
            ind = _indent_of(line)
            if ind != seq_indent:
                break
            content = line[ind:]
            if not (content == "-" or content.startswith("- ")):
                break
            rest = content[2:].lstrip() if content.startswith("- ") else ""
            item_indent = seq_indent + 2
            if not rest:
                val, idx = _parse_node(idx + 1, seq_indent + 1)
                items.append(val)
                continue
            kv = _split_yaml_key_val(rest)
            if kv is not None:
                # Inline mapping item starting on the `- ` line.
                k_raw, v_raw = kv
                key = _parse_yaml_scalar(k_raw)
                mapping: dict[Any, Any] = {}
                if v_raw in ("|", "|-", "|+", ">", ">-", ">+"):
                    val, idx = _parse_block_scalar(idx + 1, item_indent, v_raw)
                    mapping[key] = val
                elif v_raw == "":
                    nxt = _next_meaningful(idx + 1)
                    if nxt < n:
                        nxt_line = _strip_yaml_comment(raw_lines[nxt])
                        nxt_ind = _indent_of(nxt_line)
                        nxt_content = nxt_line[nxt_ind:]
                        if nxt_ind > item_indent or (
                            nxt_ind == item_indent
                            and (nxt_content == "-" or nxt_content.startswith("- "))
                        ):
                            val, idx = _parse_node(nxt, nxt_ind)
                            mapping[key] = val
                        else:
                            mapping[key] = None
                            idx += 1
                    else:
                        mapping[key] = None
                        idx += 1
                else:
                    mapping[key] = _parse_yaml_scalar(v_raw)
                    idx += 1
                # Collect any sibling keys at item_indent.
                more, idx = _parse_map(idx, item_indent, initial=mapping)
                items.append(more)
            else:
                if rest in ("|", "|-", "|+", ">", ">-", ">+"):
                    val, idx = _parse_block_scalar(idx + 1, seq_indent, rest)
                    items.append(val)
                else:
                    items.append(_parse_yaml_scalar(rest))
                    idx += 1
        return items, idx

    def _parse_map(
        idx: int, map_indent: int, *, initial: dict[Any, Any] | None = None
    ) -> tuple[dict[Any, Any], int]:
        mapping: dict[Any, Any] = {} if initial is None else initial
        while True:
            idx = _next_meaningful(idx)
            if idx >= n:
                break
            line = _strip_yaml_comment(raw_lines[idx])
            ind = _indent_of(line)
            if ind != map_indent:
                break
            content = line[ind:]
            if content == "-" or content.startswith("- "):
                break
            kv = _split_yaml_key_val(content)
            if kv is None:
                raise ValueError(f"Invalid YAML line {idx + 1}: {raw_lines[idx]!r}")
            k_raw, v_raw = kv
            key = _parse_yaml_scalar(k_raw)
            if v_raw in ("|", "|-", "|+", ">", ">-", ">+"):
                val, idx = _parse_block_scalar(idx + 1, map_indent, v_raw)
                mapping[key] = val
            elif v_raw == "":
                nxt = _next_meaningful(idx + 1)
                if nxt < n:
                    nxt_line = _strip_yaml_comment(raw_lines[nxt])
                    nxt_ind = _indent_of(nxt_line)
                    nxt_content = nxt_line[nxt_ind:]
                    if nxt_ind > map_indent or (
                        nxt_ind == map_indent and (nxt_content == "-" or nxt_content.startswith("- "))
                    ):
                        val, idx = _parse_node(nxt, nxt_ind)
                        mapping[key] = val
                    else:
                        mapping[key] = None
                        idx += 1
                else:
                    mapping[key] = None
                    idx += 1
            else:
                mapping[key] = _parse_yaml_scalar(v_raw)
                idx += 1
        return mapping, idx

    result, _ = _parse_node(0, 0)
    return result
