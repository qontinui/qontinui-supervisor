import { readFileSync, readdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

// A `var(--name)` that nothing defines is not an error to the browser: the
// declaration is dropped, or its fallback is painted. So it is checked here.
const SRC = resolve(__dirname);

const read = (file: string) => readFileSync(join(SRC, file), 'utf8');

// Only the stylesheets the app loads count as defining anything: design-kit also
// writes a theme.css under design/ that nothing here imports.
const indexCss = read('index.css');
const stylesheets = [...indexCss.matchAll(/@import\s+'([^']+)'/g)].map((m) => read(m[1]!));

const code = readdirSync(SRC, { recursive: true, encoding: 'utf8' })
  .filter((file) => /\.tsx?$/.test(file) && !/\.test\.tsx?$/.test(file))
  .map(read);

const sources = [indexCss, ...stylesheets, ...code];

function names(pattern: RegExp): Set<string> {
  return new Set(sources.flatMap((text) => [...text.matchAll(pattern)].map((m) => m[1]!)));
}

describe('CSS variables', () => {
  it('defines every variable the dashboard reads', () => {
    const used = names(/var\(\s*(--[\w-]+)/g);
    const defined = names(/(?<![\w-])(--[\w-]+)['"]?\s*:/g);

    expect(used.size).toBeGreaterThan(0);
    expect([...used].filter((name) => !defined.has(name))).toEqual([]);
  });
});
