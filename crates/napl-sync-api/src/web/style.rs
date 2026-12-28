pub const STYLE: &str = r#":root {
  --bg: #ffffff;
  --fg: #1b1f24;
  --muted: #47505a;
  --line: #727c88;
  --soft: #f1f3f5;
  --link: #0b4fcc;
  --current: #e5edfc;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #111418;
    --fg: #e8eaed;
    --muted: #b3bac4;
    --line: #808a97;
    --soft: #1b2027;
    --link: #93baff;
    --current: #1f2d49;
  }
}
* {
  box-sizing: border-box;
}
body {
  margin: 0;
  background: var(--bg);
  color: var(--fg);
  font:
    16px/1.55 system-ui,
    sans-serif;
  overflow-wrap: break-word;
}
a {
  color: var(--link);
}
:focus-visible {
  outline: 3px solid var(--link);
  outline-offset: 2px;
}
.skip {
  position: absolute;
  left: -999rem;
}
.skip:focus {
  left: 0.5rem;
  top: 0.5rem;
  z-index: 1;
  padding: 0.5rem 0.75rem;
  background: var(--bg);
}
header {
  display: flex;
  flex-wrap: wrap;
  gap: 0.75rem;
  justify-content: space-between;
  align-items: center;
  padding: 0.6rem 1.25rem;
  border-bottom: 1px solid var(--line);
}
header nav {
  display: flex;
  gap: 0.75rem;
  align-items: baseline;
}
.brand {
  display: inline-block;
  padding: 0.25rem 0;
  font-weight: 700;
}
.crumb {
  font-weight: 600;
}
.account {
  display: flex;
  flex-wrap: wrap;
  gap: 0.75rem;
  align-items: center;
}
.account form {
  margin: 0;
}
.tabs ul {
  display: flex;
  flex-wrap: wrap;
  gap: 0.25rem;
  margin: 0;
  padding: 0.5rem 1.25rem;
  list-style: none;
  border-bottom: 1px solid var(--line);
}
.tabs a {
  display: inline-block;
  padding: 0.3rem 0.7rem;
  border-radius: 0.3rem;
}
.tabs a[aria-current='page'] {
  background: var(--current);
  font-weight: 700;
}
main,
footer {
  max-width: 72rem;
  margin: 0 auto;
  padding: 0.75rem 1.25rem;
}
footer {
  border-top: 1px solid var(--line);
  color: var(--muted);
}
h1 {
  font-size: 1.6rem;
}
h2 {
  font-size: 1.3rem;
  margin-top: 2rem;
}
h3 {
  font-size: 1.1rem;
}
h4,
h5,
h6 {
  font-size: 1rem;
}
.meta,
.note {
  color: var(--muted);
}
.module {
  border-top: 1px solid var(--line);
  margin-top: 2rem;
}
.contents {
  display: flex;
  flex-wrap: wrap;
  gap: 0.25rem 1.25rem;
  padding: 0;
  list-style: none;
}
.contents a {
  display: inline-block;
  padding: 0.2rem 0;
}
.docs {
  border-left: 4px solid var(--line);
  padding-left: 1rem;
}
.subhead {
  font-weight: 700;
}
code {
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  font-size: 0.92em;
  overflow-wrap: anywhere;
}
pre {
  white-space: pre-wrap;
  padding: 0.75rem;
  background: var(--soft);
  border: 1px solid var(--line);
  border-radius: 0.3rem;
}
figure {
  margin: 1rem 0;
}
figcaption {
  font-weight: 700;
}
.scroll {
  overflow-x: auto;
  margin: 1rem 0;
}
table {
  width: 100%;
  border-collapse: collapse;
}
caption {
  text-align: left;
  font-weight: 700;
  padding: 0.4rem 0;
}
th,
td {
  border: 1px solid var(--line);
  padding: 0.45rem 0.6rem;
  text-align: left;
  vertical-align: top;
}
th {
  background: var(--soft);
}
dt {
  font-weight: 700;
}
dd {
  margin: 0 0 0.5rem;
}
summary {
  cursor: pointer;
  padding: 0.25rem 0;
}
.picker {
  display: flex;
  flex-wrap: wrap;
  gap: 0.5rem;
  align-items: center;
  margin: 0 0 1rem;
}
select,
input,
button {
  min-height: 2.25rem;
  padding: 0.3rem 0.8rem;
  font: inherit;
  color: var(--fg);
  background: var(--bg);
  border: 1px solid var(--line);
  border-radius: 0.3rem;
}
button {
  cursor: pointer;
  background: var(--soft);
}
.error {
  border-left: 4px solid var(--line);
  padding-left: 1rem;
  font-weight: 700;
}
"#;
