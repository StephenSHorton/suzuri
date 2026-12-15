// Split weights belong to children of a split. A reused pane at the tab
// root (alone or maximized) must fall back to the full-size .pane rule.
export function buildPaneLayout(tab) {
  const document = tab.el.ownerDocument
  const build = (node) => {
    if (node.pane) return node.pane.el
    const d = document.createElement("div")
    d.className = `split ${node.dir}`
    // Weight each side by the panes it holds along this direction, so
    // repeated splits come out equal instead of halving.
    const span = (n) => (n.pane || n.dir !== node.dir ? 1 : span(n.a) + span(n.b))
    const a = build(node.a), b = build(node.b)
    // A ratio (set by grow/shrink/equalize, ui/view/layout_ops.js) wins.
    const wa = node.ratio != null ? node.ratio : span(node.a)
    const wb = node.ratio != null ? 1 - node.ratio : span(node.b)
    a.style.flex = `${wa} 1 0`
    b.style.flex = `${wb} 1 0`
    d.append(a, b)
    return d
  }
  const single = tab.zoomed || tab.tree?.pane
  if (single) {
    single.el.style.flex = ""
    return single.el
  }
  return tab.tree ? build(tab.tree) : ""
}
