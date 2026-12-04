export interface Logo {
  readonly lines: string[]

  readonly width: number

  readonly height: number
}

export const LOGO: Logo = {
  lines: [
    "           @@@@@@",
    "         @@      @",
    "         @   @    @@@@",
    "        @@     @@@@@@@@@@@",
    "       @@          @@",
    "     @@@            @@@@",
    "   @@@                @  @@",
    "  @@                      @@",
    "  @                        @",
    " @@   @@              @@   @@",
    "@@    @@             @@@    @",
    "@@  @  @             @@     @",
    "@@  @@ @             @     @@",
    " @@@@  @             @    @@",
    "      @@@ @@@@@@@@@ @@ @@@@",
    "       @@@       @@ @@",
    "     @@@@@@@   @@@@@@@@",
    "    @@@@@@@     @@@@@@@@",
  ],
  width: 29,
  height: 18,
}

export function logoFor(availWidth: number, availHeight: number): Logo | null {
  const width = Math.max(1, Math.floor(availWidth))
  const height = Math.max(1, Math.floor(availHeight))
  if (LOGO.width > width) return null
  if (LOGO.height + 7 > height) return null
  return LOGO
}

export const WORDMARK: string[] = [
  "  _              _",
  " | |_ _ __(_)  __   ___",
  " | __| '__| | '_ \\ / _ \\",
  " | |_| |  | | | | |  __/",
  "  \\__|_|  |_|_| |_|\\___|",
]

export const WORDMARK_WIDTH = Math.max(...WORDMARK.map((line) => line.length))
