import { expect, test } from "bun:test"
import { branchLabel, parseCommits, parseTracking, sumNumstat } from "./git_info.ts"

test("sumNumstat adds text diffs and skips binary entries", () => {
  const out = "12\t3\tsrc/a.rs\n-\t-\timage.png\n0\t7\tsrc/b.rs\n"
  expect(sumNumstat(out)).toEqual({ added: 12, removed: 10 })
  expect(sumNumstat(null)).toEqual({ added: 0, removed: 0 })
  expect(sumNumstat("garbage\n")).toEqual({ added: 0, removed: 0 })
})

test("parseCommits splits hash from subject and respects the limit", () => {
  const out = "abc123\x1ffix: one\ndef456\x1ffeat: two\n"
  expect(parseCommits(out, 5)).toEqual([
    { hash: "abc123", subject: "fix: one" },
    { hash: "def456", subject: "feat: two" },
  ])
  expect(parseCommits(out, 1)).toHaveLength(1)
  expect(parseCommits(null, 3)).toEqual([])
  expect(parseCommits("onlyhash", 3)).toEqual([{ hash: "onlyhash", subject: "" }])
})

test("parseTracking reads behind and ahead", () => {
  expect(parseTracking("2\t5\n")).toEqual({ behind: 2, ahead: 5 })
  expect(parseTracking("0\t0")).toEqual({ behind: 0, ahead: 0 })
  expect(parseTracking(null)).toEqual({ behind: 0, ahead: 0 })
})

test("branchLabel handles named, detached and missing branches", () => {
  expect(branchLabel("main")).toBe("main")
  expect(branchLabel(" feature/x \n")).toBe("feature/x")
  expect(branchLabel("HEAD", "abc1234")).toBe("detached @abc1234")
  expect(branchLabel("HEAD")).toBe("detached")
  expect(branchLabel(null)).toBe("no branch")
})
