import atexit
import json
import os
import subprocess
import threading
from typing import Any, Dict, Iterator, List, Optional, Tuple

from pygments.lexer import Lexer
from pygments.token import (
    Comment,
    Keyword,
    Name,
    Number,
    Operator,
    Punctuation,
    String,
    Text,
    Token,
)


class _CompileServer:
    """A persistent `dolang -m compile server` process.

    Shared by every `DoLexer` instance that requests the same command --
    MkDocs may construct several lexer instances over one build, and each
    renders many code fences, so one live process serves all of them instead
    of every fence separately paying `dolang`'s extension-loading startup
    cost (the whole reason this class exists; see `-m compile server`'s doc
    comment in `dolang-shell/entrypoint/compile.dol`).
    """

    _instances: Dict[Tuple[str, ...], "_CompileServer"] = {}
    _instances_lock = threading.Lock()

    def __init__(self, command: List[str]):
        self._command = command
        self._proc: Optional[subprocess.Popen] = None
        self._lock = threading.Lock()

    @classmethod
    def get(cls, command: List[str]) -> "_CompileServer":
        key = tuple(command)
        with cls._instances_lock:
            server = cls._instances.get(key)
            if server is None:
                server = cls(command)
                cls._instances[key] = server
            return server

    @classmethod
    def _shutdown_all(cls) -> None:
        with cls._instances_lock:
            servers = list(cls._instances.values())
        for server in servers:
            server._shutdown()

    def _shutdown(self) -> None:
        with self._lock:
            if self._proc is not None and self._proc.poll() is None:
                self._proc.terminate()
            self._proc = None

    def _start(self) -> subprocess.Popen:
        return subprocess.Popen(
            self._command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )

    def request(self, payload: dict) -> dict:
        """Sends one JSON request line, returns the decoded JSON response.

        The process is started lazily on first use. If it has died (crashed,
        or killed by something else entirely) it's restarted once and the
        request retried, so a single bad process doesn't wedge every
        remaining code block in the build.
        """
        line = (json.dumps(payload) + "\n").encode("utf-8")
        with self._lock:
            for attempt in range(2):
                if self._proc is None or self._proc.poll() is not None:
                    self._proc = self._start()
                try:
                    self._proc.stdin.write(line)
                    self._proc.stdin.flush()
                    response_line = self._proc.stdout.readline()
                    if not response_line:
                        raise BrokenPipeError("dolang compile server closed its output")
                    return json.loads(response_line.decode("utf-8"))
                except (BrokenPipeError, OSError):
                    self._proc = None
                    if attempt == 1:
                        raise
        raise AssertionError("unreachable")


atexit.register(_CompileServer._shutdown_all)


class DoLexer(Lexer):
    name = "Do"
    aliases = ["dolang", "dol"]
    filenames = ["*.dol"]
    mimetypes = ["text/x-dolang"]

    def __init__(self, **options):
        """
        Initialize the lexer.

        Options:
            json_file: Path to JSON file containing `dolang -m compile extract
                --tokens` output. Bypasses the compile server entirely.
            highlighter_command: The one-shot `dolang -m compile extract` command (list of
                strings). Defaults to DOLANG_HIGHLIGHT env var if set, otherwise
                "dolang -m compile extract". The persistent server command is derived from
                this by replacing a trailing "extract" with "server" (or appending "server"
                if it doesn't end in "extract").
        """
        super().__init__(**options)
        self.json_file = options.get("json_file")
        self.highlighter_command = options.get("highlighter_command")
        self._payload = None

    def get_tokens_unprocessed(self, text: str) -> Iterator[Tuple[int, Token, str]]:
        # Load the extractor payload (will execute the extractor if needed)
        payload = self._load_payload(text)

        if not payload or not text:
            # Fallback to text if no payload or source text available
            yield 0, Text, text
            return

        # Process and sort tokens by start position
        processed_tokens = self._process_tokens(payload, text)

        # Generate complete token stream with gaps filled as Text
        current_pos = 0

        for start_offset, token_type, token_text in processed_tokens:
            # Fill gap before this token with Text
            if start_offset > current_pos:
                gap_text = (text)[current_pos:start_offset]
                if gap_text:
                    yield current_pos, Text, gap_text

            # Yield the actual token
            yield start_offset, token_type, token_text
            current_pos = start_offset + len(token_text)

        # Fill remaining text as Text
        if current_pos < len((text)):
            remaining_text = (text)[current_pos:]
            if remaining_text:
                yield current_pos, Text, remaining_text

    # Token kind to priority table
    # Lower number = higher priority (selected when multiple tokens at same offset)
    _TOKEN_PRIORITY_TABLE = {
        # Regular token kinds (priority 0 = highest)
        "COMMENT": 0,
        "CONSTANT": 0,
        "DELIM": 0,
        "ESCAPE": 0,
        "FIELD": 0,
        "KEY": 1,
        "MODULE_NAME": 0,
        "MODULE_ITEM": 1,
        "KEYWORD": 0,
        "LITERAL": 0,
        "NUMBER": 0,
        "OPERATOR": 0,
        "STRING_DELIM": 0,
        "VARIABLE": 0,
        "SIGIL": 0,
        # Errors, synthesized as low-priority candidates
        "ERROR": 100,  # Low priority - overshadowed by regular tokens
    }

    def _get_token_priority(self, kind: str) -> int:
        """Get priority for token kind. Lower number = higher priority."""
        return self._TOKEN_PRIORITY_TABLE.get(kind, 0)

    def _process_tokens(self, payload: dict, source_text: str) -> list:
        line_starts = self._line_starts(source_text)
        nodes = payload.get("nodes", [])

        # Errors ride through the same span/priority pipeline as tokens, as
        # low-priority candidates: a real token at the same span always wins,
        # but an uncovered error span still surfaces (as Token.Error, logged
        # below) rather than silently vanishing. Warnings and lints don't
        # affect highlighting.
        candidates = list(payload.get("tokens", [])) + [
            {"kind": "ERROR", "span": (d.get("span") or {}).get("span")}
            for d in payload.get("diagnostics", [])
            if d.get("severity") == "ERROR"
            and (d.get("span") or {}).get("unit") is None
        ]

        # First, collect all valid tokens with their metadata
        token_candidates = []

        for token_info in candidates:
            span = token_info.get("span") or {}
            start_pos = span.get("start", {})
            line = start_pos.get("line", 0)

            # Skip tokens beyond source text
            if line >= len(line_starts):
                continue

            # The column and length count characters, as Python indexes text
            start_index = line_starts[line] + start_pos.get("column", 0)
            end_index = min(start_index + span.get("len", 0), len(source_text))

            # Skip empty spans
            if start_index >= end_index:
                continue

            # Extract the actual text from source
            token_text = source_text[start_index:end_index]

            kind = token_info.get("kind", "text")

            # Get priority for this token kind
            priority = self._get_token_priority(kind)

            # Map Do token kind to Pygments token type
            token_type = self._map_token_type(token_info)

            # Apply node/context modifiers for richer highlighting
            token_type = self._apply_modifiers(token_type, token_info, nodes)

            token_candidates.append((start_index, priority, token_type, token_text))

        # Sort by start offset, then by priority (lower priority number = higher priority)
        token_candidates.sort(key=lambda x: (x[0], x[1]))

        # Keep the first (highest priority) token at each start offset, and
        # drop any that starts inside one already kept, which would repeat
        # its text in the output
        processed = []
        end = 0

        for start_offset, priority, token_type, token_text in token_candidates:
            if start_offset < end:
                continue
            if token_type == Token.Error:
                print(f"WARNING: error in block\n{source_text}")
            processed.append((start_offset, token_type, token_text))
            end = start_offset + len(token_text)

        return processed

    def _line_starts(self, text: str) -> list:
        """The character index each line of `text` starts at."""
        return [0] + [index + 1 for index, ch in enumerate(text) if ch == "\n"]

    def _load_payload(self, text: str) -> dict:
        if self._payload is not None:
            return self._payload

        if self.json_file:
            # Load from file (existing behavior)
            with open(self.json_file, "r", encoding="utf-8") as f:
                payload = json.load(f)
        else:
            payload = self._request_from_server(text)

        # Without tokens every fence would render as undifferentiated text, so
        # say what is missing rather than quietly highlighting nothing.
        if payload and "tokens" not in payload:
            raise RuntimeError(
                "extractor payload has no tokens; produce it with --tokens"
            )

        self._payload = payload
        return payload

    def _base_command(self) -> List[str]:
        if self.highlighter_command:
            return list(self.highlighter_command)
        if os.environ.get("DOLANG_HIGHLIGHT"):
            return os.environ["DOLANG_HIGHLIGHT"].split()
        return ["dolang", "-m", "compile", "extract"]

    def _server_command(self) -> List[str]:
        base = self._base_command()
        if base and base[-1] == "extract":
            return base[:-1] + ["server"]
        return base + ["server"]

    def _request_from_server(self, source_text: str) -> dict:
        server = _CompileServer.get(self._server_command())
        # Highlighting is what the source's tokens are for, so this is the one
        # caller that asks for them.
        response = server.request({"source": source_text, "tokens": True})
        if "error" in response:
            raise RuntimeError(f"dolang compile server failed: {response['error']}")
        return response

    # Each Pygments type stands for one of the playground's token kinds (see
    # `classify_token` in dolang-wasm/src/analysis.rs), so `extra.css` can
    # colour a fence as the playground colours the same source.
    _KIND_TOKENS = {
        "ANNOTATION": Name.Decorator,  # annotation
        "BINDER": Name.Variable.Class,  # type-parameter
        "COMMENT": Comment,
        "CONSTANT": Name.Constant,
        "DELIM": Punctuation,
        "ESCAPE": String.Escape,
        "FIELD": Name.Property,
        "KEY": Name.Property,
        "KEYWORD": Keyword,
        "LITERAL": String,
        "METHOD": Name.Function,
        "MODULE_ITEM": Name.Property,
        "MODULE_NAME": Name.Namespace,
        "NUMBER": Number,
        "OPERATOR": Operator,
        "SIGIL": Punctuation.Marker,  # sigil
        "STRING_DELIM": String.Double,
        "TYPE": Keyword.Type,  # type
        "TYPE_KEY": Name.Property,
        "VARIABLE": Name.Variable,
        "ERROR": Token.Error,
    }

    _BINDERS = (
        "PosBinder",
        "KeyBinder",
        "PosRestBinder",
        "KeyRestBinder",
        "MixedRestBinder",
    )
    _PARAMS = ("PositionalParam", "KeyParam", "RestParam", "SelfParam")
    _FUNCTIONS = ("Function", "Method", "SpecialMethod")

    def _map_token_type(self, token_info: Dict[str, Any]) -> Token:
        return self._KIND_TOKENS.get(token_info.get("kind", "text"), Text)

    def _apply_modifiers(
        self, base_token: Token, token_info: Dict[str, Any], nodes: List[dict]
    ) -> Token:
        kind = token_info.get("kind")
        ref = token_info.get("ref")
        node_kind = (
            nodes[ref]["kind"] if ref is not None and 0 <= ref < len(nodes) else None
        )
        call = token_info.get("context") == "CALL"

        if kind == "FIELD":
            return Name.Function if call else Name.Property
        if kind == "TYPE":
            return Name.Variable.Class if node_kind in self._BINDERS else Keyword.Type
        if kind != "VARIABLE":
            return base_token

        # What the name refers to, and whether it is called
        if node_kind == "Class" or node_kind in self._BINDERS:
            return Name.Class
        if call or node_kind in self._FUNCTIONS:
            return Name.Function
        if node_kind in self._PARAMS:
            return Name.Variable.Magic  # parameter
        if node_kind in ("PreludeModule", "ImportModule"):
            return Name.Namespace
        return Name.Variable


__all__ = ["DoLexer"]
