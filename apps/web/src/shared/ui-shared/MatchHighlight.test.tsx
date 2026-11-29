import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { MatchHighlight } from "@/shared/ui-shared/MatchHighlight";
import { matchRanges } from "@/shared/ui-shared/matchHighlight";

function marks(container: HTMLElement): (string | null)[] {
  return Array.from(container.querySelectorAll("mark")).map((element) => element.textContent);
}

describe("MatchHighlight", () => {
  it("highlights every whitespace separated query term regardless of case", () => {
    const text = "RSSH access on PXM-PIPING01";
    const { container } = render(<MatchHighlight text={text} query="  rssH   pxm " />);

    expect(marks(container)).toEqual(["RSSH", "PXM"]);
    expect(container.textContent).toBe(text);
  });

  it("merges overlapping matches so a character is shown once", () => {
    const { container } = render(<MatchHighlight text="abab" query="ab ba" />);

    expect(marks(container)).toEqual(["abab"]);
    expect(container.textContent).toBe("abab");
  });

  it("reports merged ranges sorted in text order", () => {
    expect(matchRanges("zz ab zz", "zz ab")).toEqual([
      { start: 0, end: 2 },
      { start: 3, end: 5 },
      { start: 6, end: 8 },
    ]);
  });

  it("reports ranges as code point offsets so an astral character counts once", () => {
    expect(matchRanges("a🚀b", "b")).toEqual([{ start: 2, end: 3 }]);
  });

  it("treats regular expression metacharacters as literal text", () => {
    const text = "config 1.2.* (draft) [x]";
    const { container } = render(<MatchHighlight text={text} query="1.2.* ( [" />);

    expect(marks(container)).toEqual(["1.2.*", "(", "["]);
    expect(container.textContent).toBe(text);
  });

  it("leaves the text alone for an empty or whitespace only query", () => {
    const { container } = render(<MatchHighlight text="pxm-piping01" query="   " />);

    expect(container.querySelectorAll("mark")).toHaveLength(0);
    expect(container.textContent).toBe("pxm-piping01");
    expect(matchRanges("pxm-piping01", "")).toEqual([]);
  });

  it("keeps astral emoji and Cyrillic names whole instead of splitting a surrogate pair", () => {
    const text = "🔧 Сервер-Москва";
    const { container } = render(<MatchHighlight text={text} query="🔧 сервер" />);

    expect(marks(container)).toEqual(["🔧", "Сервер"]);
    expect(Array.from(marks(container)[0] ?? "")).toHaveLength(1);
    expect(container.textContent).toBe(text);
  });

  it("highlights an identical non-ASCII character whose lowercase expands", () => {
    expect(matchRanges("İ", "İ")).toEqual([{ start: 0, end: 1 }]);
    expect(matchRanges("aİb", "i")).toEqual([{ start: 1, end: 2 }]);

    const { container } = render(<MatchHighlight text="İstanbul" query="İ" />);
    expect(marks(container)).toEqual(["İ"]);
    expect(container.textContent).toBe("İstanbul");
  });

  it("renders markup looking input as literal text without creating elements inside the mark", () => {
    const text = "<script>alert(1)</script>";
    const { container } = render(<MatchHighlight text={text} query="alert" />);

    expect(marks(container)).toEqual(["alert"]);
    expect(container.textContent).toBe(text);
    expect(container.querySelector("script")).toBeNull();
    expect(container.querySelector("mark")?.childElementCount).toBe(0);
  });
});
