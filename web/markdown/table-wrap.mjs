// Keep short CJK list items intact without changing ordinary prose.
export function prepareTables(root) {
  const list = /^[\p{Script=Han}]{1,8}(?:[、，；][\p{Script=Han}]{1,8})+$/u;
  const skip = 'code, pre, kbd, samp, math, svg, .katex, .math, script, style, textarea, [contenteditable]';
  for (const cell of root.querySelectorAll('th, td')) {
    const walker = document.createTreeWalker(cell, NodeFilter.SHOW_TEXT);
    const nodes = [];
    for (let node; (node = walker.nextNode());) {
      if (/[,;、，；/\\?&#]/.test(node.data) && !node.parentElement.closest(skip)
          && node.parentElement.closest('th, td') === cell) nodes.push(node);
    }
    for (const node of nodes) {
      const text = node.data;
      const compact = list.test(text);
      const output = compact ? document.createElement('span') : document.createDocumentFragment();
      if (compact) output.className = 'table-list';
      let start = 0;
      for (const match of text.matchAll(/[,;、，；/\\?&#](?=\S)/g)) {
        const i = match.index;
        const separator = text[i];
        if (!i || /\s/.test(text[i - 1])) continue;
        // Preserve numeric grouping, dates, fractions and URL schemes.
        if (/\d/.test(text[i - 1]) && /\d/.test(text[i + 1]) && /[,/\\]/.test(separator)) continue;
        if (separator === '/' && (text[i - 1] === '/' || text[i + 1] === '/')) continue;
        if ('?&#'.includes(separator) && !text.includes('://') && !node.parentElement.closest('a')) continue;
        output.append(text.slice(start, i + 1), document.createElement('wbr'));
        start = i + 1;
      }
      if (!start) continue;
      output.append(text.slice(start));
      node.replaceWith(output);
    }
  }
}
