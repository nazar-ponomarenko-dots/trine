// Pure parsing of git plumbing output for the task card. All commands are run
// elsewhere; keeping the parsers here makes them testable without a repo.

export interface GitCommit {
  hash: string
  subject: string
}

export interface LineCounts {
  added: number
  removed: number
}

/** Sum `git diff --numstat` (binary entries are "-" and are skipped). */
export function sumNumstat(output: string | null): LineCounts {
  let added = 0
  let removed = 0
  for (const line of (output ?? "").split("\n")) {
    const [a, r] = line.split("\t")
    if (!a || a === "-") continue
    added += Number(a) || 0
    removed += Number(r) || 0
  }
  return { added, removed }
}

/** Parse `git log --format=%h%x1f%s`. */
export function parseCommits(output: string | null, limit: number): GitCommit[] {
  return (output ?? "")
    .split("\n")
    .filter(Boolean)
    .slice(0, Math.max(0, limit))
    .map((line) => {
      const [hash, subject] = line.split("\x1f")
      return { hash: hash ?? "", subject: subject ?? "" }
    })
}

/** Parse `git rev-list --left-right --count @{upstream}...HEAD` (behind, ahead). */
export function parseTracking(output: string | null): { ahead: number; behind: number } {
  if (!output) return { ahead: 0, behind: 0 }
  const [behind, ahead] = output.trim().split(/\s+/).map((value) => Number(value) || 0)
  return { ahead: ahead ?? 0, behind: behind ?? 0 }
}

/** A readable branch label, including a detached HEAD. */
export function branchLabel(raw: string | null, detachedHash?: string | null): string {
  const name = (raw ?? "").trim()
  if (!name) return "no branch"
  if (name !== "HEAD") return name
  const hash = (detachedHash ?? "").trim()
  return hash ? `detached @${hash}` : "detached"
}
