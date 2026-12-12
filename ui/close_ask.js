// What the box says when closing a tab would end something (app.js
// mayCloseTab). No DOM, so node tests it (ui/test/close_ask.test.mjs).

const SHOWN = 3

// "claude in suzuri", "claude in suzuri and node in web", "a, b, c and 2 more".
export function listed(running) {
  const named = running.slice(0, SHOWN)
  const more = running.length - named.length
  if (more) return `${named.join(", ")} and ${more} more`
  return named.length > 1 ? `${named.slice(0, -1).join(", ")} and ${named.at(-1)}` : named[0] ?? ""
}

// The box for closing a tab, or null to close without asking.
//   running: the programs the close would end (panes_running)
//   last: it is the only tab, so closing it quits (Go suzuri always asks then)
export function closeAsk(running, last) {
  const n = running.length
  const what = n ? `Still running: ${listed(running)}. ${last ? "Quitting" : "Closing the tab"} ends ${n === 1 ? "it" : "them"}.` : ""
  if (last) return { title: "Quit suzuri?", body: what || "This is the last tab. Close the window?", yes: "Quit", no: "Cancel" }
  if (!n) return null
  return { title: "Close this tab?", body: what, yes: "Close tab", no: "Cancel" }
}
