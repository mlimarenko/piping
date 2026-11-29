export interface JsonObjectDiagnostic {
  /** 0-based character offset in the source string. */
  offset: number;
  /** 1-based line number. */
  line: number;
  /** 1-based column number. */
  column: number;
  /** JSON path to the failing value or member, e.g. `$` or `$.ntp[0]`. */
  path: string;
  /** Whether the failure is invalid JSON syntax or a non-object root value. */
  reason: "syntax" | "not_object";
  /** Human-readable diagnostic summary. */
  message: string;
}

export interface JsonObjectInspection {
  valid: boolean;
  parsed: Record<string, unknown> | null;
  diagnostic: JsonObjectDiagnostic | null;
}

function offsetToLineColumn(raw: string, offset: number): { line: number; column: number } {
  const clamped = Math.max(0, Math.min(offset, raw.length));
  let line = 1;
  let column = 1;
  for (let i = 0; i < clamped; i += 1) {
    if (raw[i] === "\n") {
      line += 1;
      column = 1;
    } else {
      column += 1;
    }
  }
  return { line, column };
}

function formatJsonPath(segments: ReadonlyArray<string | number>): string {
  let out = "$";
  for (const segment of segments) {
    if (typeof segment === "number") {
      out += `[${segment}]`;
    } else if (/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(segment)) {
      out += `.${segment}`;
    } else {
      out += `[${JSON.stringify(segment)}]`;
    }
  }
  return out;
}

class JsonSyntaxFailure extends Error {
  readonly offset: number;
  readonly path: string;

  constructor(message: string, offset: number, path: ReadonlyArray<string | number>) {
    super(message);
    this.offset = offset;
    this.path = formatJsonPath(path);
  }
}

function locateJsonSyntaxError(raw: string): { offset: number; path: string; message: string } {
  let pos = 0;
  const len = raw.length;
  const path: Array<string | number> = [];

  const skipWs = () => {
    while (pos < len) {
      const ch = raw.charCodeAt(pos);
      if (ch === 0x20 || ch === 0x09 || ch === 0x0a || ch === 0x0d) {
        pos += 1;
      } else {
        break;
      }
    }
  };

  const fail = (message: string, offset = pos): never => {
    throw new JsonSyntaxFailure(message, Math.max(0, Math.min(offset, len)), path);
  };

  const parseString = (): string => {
    const start = pos;
    if (raw[pos] !== '"') fail("Expected string", start);
    pos += 1;
    let out = "";
    while (pos < len) {
      const ch = raw[pos]!;
      const code = raw.charCodeAt(pos);
      if (ch === '"') {
        pos += 1;
        return out;
      }
      if (ch === "\\") {
        pos += 1;
        if (pos >= len) fail("Unterminated escape sequence", pos);
        const esc = raw[pos]!;
        if (esc === '"' || esc === "\\" || esc === "/" || esc === "b" || esc === "f" || esc === "n" || esc === "r" || esc === "t") {
          out += esc;
          pos += 1;
        } else if (esc === "u") {
          const hex = raw.slice(pos + 1, pos + 5);
          if (!/^[0-9a-fA-F]{4}$/.test(hex)) fail("Invalid unicode escape", pos);
          out += String.fromCharCode(parseInt(hex, 16));
          pos += 5;
        } else {
          fail("Invalid escape character", pos);
        }
        continue;
      }
      if (code < 0x20) fail("Unescaped control character in string", pos);
      out += ch;
      pos += 1;
    }
    fail("Unterminated string", start);
    return out;
  };

  const parseNumber = () => {
    const start = pos;
    if (raw[pos] === "-") pos += 1;
    if (pos >= len) fail("Invalid number", start);
    if (raw[pos] === "0") {
      pos += 1;
    } else if (raw[pos]! >= "1" && raw[pos]! <= "9") {
      while (pos < len && raw[pos]! >= "0" && raw[pos]! <= "9") pos += 1;
    } else {
      fail("Invalid number", pos);
    }
    if (raw[pos] === ".") {
      pos += 1;
      if (pos >= len || raw[pos]! < "0" || raw[pos]! > "9") fail("Invalid fractional number", pos);
      while (pos < len && raw[pos]! >= "0" && raw[pos]! <= "9") pos += 1;
    }
    if (raw[pos] === "e" || raw[pos] === "E") {
      pos += 1;
      if (raw[pos] === "+" || raw[pos] === "-") pos += 1;
      if (pos >= len || raw[pos]! < "0" || raw[pos]! > "9") fail("Invalid exponent", pos);
      while (pos < len && raw[pos]! >= "0" && raw[pos]! <= "9") pos += 1;
    }
  };

  const parseLiteral = (literal: string) => {
    if (raw.slice(pos, pos + literal.length) !== literal) {
      fail(`Unexpected token`, pos);
    }
    pos += literal.length;
  };

  const parseObject = () => {
    pos += 1; // '{'
    skipWs();
    if (raw[pos] === "}") {
      pos += 1;
      return;
    }
    while (pos < len) {
      skipWs();
      if (raw[pos] !== '"') fail("Expected property name", pos);
      const key = parseString();
      skipWs();
      if (raw[pos] !== ":") fail("Expected ':' after property name", pos);
      pos += 1;
      path.push(key);
      parseValue();
      path.pop();
      skipWs();
      if (raw[pos] === ",") {
        pos += 1;
        skipWs();
        if (raw[pos] === "}") fail("Trailing comma in object", pos);
        continue;
      }
      if (raw[pos] === "}") {
        pos += 1;
        return;
      }
      fail("Expected ',' or '}' in object", pos);
    }
    fail("Unterminated object", pos);
  };

  const parseArray = () => {
    pos += 1; // '['
    skipWs();
    if (raw[pos] === "]") {
      pos += 1;
      return;
    }
    let index = 0;
    while (pos < len) {
      path.push(index);
      parseValue();
      path.pop();
      index += 1;
      skipWs();
      if (raw[pos] === ",") {
        pos += 1;
        skipWs();
        if (raw[pos] === "]") fail("Trailing comma in array", pos);
        continue;
      }
      if (raw[pos] === "]") {
        pos += 1;
        return;
      }
      fail("Expected ',' or ']' in array", pos);
    }
    fail("Unterminated array", pos);
  };

  const parseValue = () => {
    skipWs();
    if (pos >= len) fail("Unexpected end of JSON input", pos);
    const ch = raw[pos]!;
    if (ch === "{") return parseObject();
    if (ch === "[") return parseArray();
    if (ch === '"') {
      parseString();
      return;
    }
    if (ch === "-" || (ch >= "0" && ch <= "9")) return parseNumber();
    if (ch === "t") return parseLiteral("true");
    if (ch === "f") return parseLiteral("false");
    if (ch === "n") return parseLiteral("null");
    fail(`Unexpected token '${ch}'`, pos);
  };

  try {
    parseValue();
    skipWs();
    if (pos < len) fail("Unexpected trailing characters", pos);
    return { offset: 0, path: "$", message: "Invalid JSON" };
  } catch (error) {
    if (error instanceof JsonSyntaxFailure) {
      return { offset: error.offset, path: error.path, message: error.message };
    }
    return { offset: 0, path: "$", message: "Invalid JSON" };
  }
}

/**
 * Validate a JSON object layer and return exact line, column, character offset,
 * and JSON path when invalid. Shared by the CodeMirror JSON linter and form
 * editors so inline diagnostics and jump-to-error agree across browsers.
 */
export function inspectJsonObject(raw: string): JsonObjectInspection {
  try {
    const value: unknown = JSON.parse(raw);
    if (value !== null && typeof value === "object" && !Array.isArray(value)) {
      return { valid: true, parsed: value as Record<string, unknown>, diagnostic: null };
    }
    const offset = Math.max(0, raw.search(/\S/));
    const { line, column } = offsetToLineColumn(raw, offset);
    return {
      valid: false,
      parsed: null,
      diagnostic: {
        offset,
        line,
        column,
        path: "$",
        reason: "not_object",
        message: "JSON value must be an object",
      },
    };
  } catch {
    const located = locateJsonSyntaxError(raw);
    const { line, column } = offsetToLineColumn(raw, located.offset);
    return {
      valid: false,
      parsed: null,
      diagnostic: {
        offset: located.offset,
        line,
        column,
        path: located.path,
        reason: "syntax",
        message: located.message,
      },
    };
  }
}
