// Writes down what a document says, run in guise's isolated world, where the page cannot
// see it. Goes by what is drawn: what a style hides is left out, and what is in a shadow
// tree the page left open is taken where it shows.
(({ format, selector, mainOnly }) => {
  // Read past the elements a page can put in front of these by giving them such a name.
  const get = (type, name) => {
    const { get } = Object.getOwnPropertyDescriptor(type.prototype, name);
    return node => get.call(node);
  };
  const childNodes = get(Node, 'childNodes');
  const parentElement = get(Node, 'parentElement');
  const page = {
    url: location.href,
    title: get(Document, 'title')(document),
    content_type: get(Document, 'contentType')(document),
  };
  const body = get(Document, 'body')(document) || document.documentElement;
  const marked = format === 'markdown';

  const HEADINGS = 'h1, h2, h3, h4, h5, h6';
  const SKIPPED = new Set([
    'script', 'style', 'noscript', 'template', 'svg', 'canvas', 'video', 'audio', 'object',
    'embed', 'input', 'textarea', 'datalist',
  ]);
  const PASSAGES = new Set([
    'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'pre', 'blockquote', 'dl', 'figure', 'hr',
  ]);

  // Text being put together: how far it is from what comes next, in line breaks or a
  // space, is decided once there is something next. `flat` keeps it to a single line.
  const sheet = flat => ({ flat, text: '', gap: 0, space: false, lead: false });
  const apart = (to, lines) => {
    if (to.flat) to.space = true;
    else if (to.text) to.gap = Math.max(to.gap, lines);
  };
  const put = (to, text) => {
    if (!text) return;
    if (to.gap) to.text += '\n'.repeat(to.gap);
    else if (to.space && to.text) to.text += ' ';
    else if (to.space) to.lead = true;
    to.text += text;
    to.gap = 0;
    to.space = false;
  };
  const words = (to, text) => {
    text = text.replace(/\s+/g, ' ');
    if (text.startsWith(' ')) to.space = true;
    put(to, text.trim());
    if (text.endsWith(' ')) to.space = true;
  };
  const newline = to => {
    if (to.flat) to.space = true;
    else if (to.text) to.gap = Math.min(to.gap + 1, 2);
  };

  const styleOf = node => getComputedStyle(node);
  const drawn = (node, style) =>
    style.display === 'contents' || (style.display !== 'none' && node.checkVisibility());
  const isDrawn = node => drawn(node, styleOf(node));
  const inside = node => {
    // Folded away, although nothing about the text itself says so.
    if (styleOf(node).contentVisibility === 'hidden') return [];
    if (node.localName === 'details' && !node.open) {
      return [...node.children].filter(child => child.localName === 'summary').slice(0, 1);
    }
    if (node.shadowRoot) return childNodes(node.shadowRoot);
    const given = node.localName === 'slot' ? node.assignedNodes() : [];
    return given.length ? given : childNodes(node);
  };
  const absolute = url => (/[()]/.test(url) ? `<${url}>` : url);
  // Where a link leads, if that is anywhere but this document.
  const target = link => {
    if (!/^(https?|mailto|tel|ftp|file):/.test(link.href)) return null;
    return link.href.split('#')[0] === page.url.split('#')[0] && link.hash
      ? null
      : absolute(link.href);
  };

  // What `main_only` leaves out: what is around the page's subject.
  const around = (node, how) => {
    if (how === 'nav') return node.matches('nav, [role=navigation]');
    if (how !== 'all') return false;
    if (node.matches('header, footer')) {
      return !parentElement(node)?.closest('article, main, section');
    }
    return node.matches(
      'nav, aside, [role=navigation], [role=banner], [role=contentinfo], [role=complementary]',
    );
  };

  const all = (nodes, to, look) => {
    for (const node of nodes) visit(node, to, look);
  };
  // A few words with something around them, which stays apart from the spaces they have.
  const wrapped = (node, to, look, wrap) => {
    const own = sheet(true);
    all(inside(node), own, look);
    if (own.lead || (own.space && !own.text)) to.space = true;
    put(to, wrap(own.text));
    if (own.space) to.space = true;
  };
  const passage = (node, to, look, lines, wrap) => {
    const own = sheet(false);
    all(inside(node), own, look);
    if (!own.text) return;
    apart(to, lines);
    put(to, wrap(own.text.split('\n')).join('\n'));
    apart(to, lines);
  };

  // Rows and columns that mean something, not a table a page is laid out with.
  const isData = table => {
    if (/^(none|presentation)$/.test(table.getAttribute('role') || '')) return false;
    if (table.querySelector('table')) return false;
    if (table.querySelector('th')) return true;
    return (
      table.rows.length > 1 &&
      [...table.rows].some(row => row.cells.length > 1) &&
      !table.querySelector(`${HEADINGS}, ul, ol, pre, blockquote`)
    );
  };
  const rowsOf = (table, look) => {
    const taken = [];
    const rows = [];
    for (const row of table.rows) {
      if (!isDrawn(row)) continue;
      const cells = [];
      let at = 0;
      const skipTaken = () => {
        for (; taken[at] > 0; at++) {
          taken[at] -= 1;
          cells[at] = '';
        }
      };
      for (const cell of row.cells) {
        if (!isDrawn(cell)) continue;
        skipTaken();
        const own = sheet(true);
        all(inside(cell), own, look);
        for (let i = 0; i < Math.min(cell.colSpan, 100); i++, at++) {
          cells[at] = i ? '' : own.text;
          taken[at] = cell.rowSpan - 1;
        }
      }
      skipTaken();
      if (cells.some(Boolean)) rows.push(cells);
    }
    return rows;
  };
  const table = (node, to, look) => {
    apart(to, 2);
    if (node.caption && isDrawn(node.caption)) {
      visit(node.caption, to, look);
      apart(to, 2);
    }
    const rows = rowsOf(node, look);
    if (!rows.length) return;
    const width = Math.max(...rows.map(row => row.length));
    const lines = rows.map(row => {
      const cells = Array.from({ length: width }, (_, i) => row[i] || '');
      return marked
        ? `| ${cells.map(cell => cell.replace(/\|/g, '\\|')).join(' | ')} |`
        : cells.join('\t').trimEnd();
    });
    if (marked) lines.splice(1, 0, `|${' --- |'.repeat(width)}`);
    put(to, lines.join('\n'));
    apart(to, 2);
  };

  const visit = (node, to, look) => {
    if (node.nodeType === Node.TEXT_NODE || node.nodeType === Node.CDATA_SECTION_NODE) {
      if (!look.shown) return;
      if (!look.lines) return words(to, node.data);
      node.data.split('\n').forEach((line, i) => {
        if (i) newline(to);
        words(to, line);
      });
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE) return;
    const name = node.localName;
    if (SKIPPED.has(name)) return;
    const style = styleOf(node);
    if (!drawn(node, style) || around(node, look.without)) return;
    const shown = style.visibility === 'visible';
    look = { ...look, shown, lines: /^(pre|break-spaces)/.test(style.whiteSpace) };

    if (name === 'li') look.item = true;

    const isBlock = !/^(inline|contents|ruby|math)/.test(style.display);
    const generic = () => {
      // Buttons and the like that stand next to each other, but not the letters of a
      // word that moves.
      const beside = /^inline-/.test(style.display) && node.textContent.trim().length > 1;
      const between = () => {
        if (PASSAGES.has(name)) apart(to, 2);
        else if (isBlock) apart(to, 1);
        else if (beside) to.space = true;
      };
      between();
      all(inside(node), to, look);
      between();
    };

    switch (name) {
      case 'br':
        return newline(to);
      case 'select':
        if (shown) words(to, ` ${[...node.selectedOptions].map(o => o.label).join(', ')} `);
        return;
      case 'math': {
        const source = node.querySelector('annotation');
        if (shown) words(to, (source || node).textContent);
        return;
      }
      case 'ul':
      case 'ol':
      case 'menu': {
        const step = node.reversed ? -1 : 1;
        const first = node.reversed && !node.hasAttribute('start')
          ? node.querySelectorAll(':scope > li').length
          : node.start;
        const count = name === 'ol' ? { at: first - step, step } : null;
        const lines = look.item ? 1 : 2;
        apart(to, lines);
        all(inside(node), to, { ...look, count });
        return apart(to, lines);
      }
      case 'table':
        if (!to.flat && isData(node)) return table(node, to, look);
        return generic();
      case 'td':
      case 'th':
        // In a table that is only there for the layout.
        all(inside(node), to, look);
        to.space = true;
        return;
      case 'pre': {
        if (!shown || to.flat) return generic();
        const text = node.innerText.replace(/\s+$/, '');
        if (!text) return;
        apart(to, 2);
        if (marked) {
          const of = node.querySelector('code') || node;
          const language = /\blang(?:uage)?-([\w+#-]+)/.exec(`${of.className} ${node.className}`);
          const ticks = Math.max(2, ...(text.match(/`+/g) || []).map(run => run.length)) + 1;
          const fence = '`'.repeat(ticks);
          put(to, `${fence}${language ? language[1] : ''}\n${text}\n${fence}`);
        } else {
          put(to, text);
        }
        return apart(to, 2);
      }
    }
    if (!marked) return generic();

    switch (name) {
      case 'h1':
      case 'h2':
      case 'h3':
      case 'h4':
      case 'h5':
      case 'h6': {
        if (to.flat) return generic();
        apart(to, 2);
        const link = look.link;
        wrapped(node, to, { ...look, link: null }, text => {
          if (!text) return '';
          return `${'#'.repeat(+name[1])} ${link ? `[${text}](${link})` : text}`;
        });
        return apart(to, 2);
      }
      case 'li': {
        const { count } = look;
        if (count) count.at = node.hasAttribute('value') ? node.value : count.at + count.step;
        if (to.flat) return generic();
        const mark = count ? `${count.at}. ` : '- ';
        const pad = ' '.repeat(mark.length);
        return passage(node, to, { ...look, count: null }, 1, lines =>
          lines.map((line, i) => (i ? line && pad + line : mark + line)),
        );
      }
      case 'blockquote':
        if (to.flat) return generic();
        return passage(node, to, { ...look, item: false }, 2, lines =>
          lines.map(line => `> ${line}`.trimEnd()),
        );
      case 'hr':
        if (to.flat || !shown) return;
        apart(to, 2);
        put(to, '---');
        return apart(to, 2);
      case 'del':
      case 's':
        return wrapped(node, to, look, text => text && `~~${text}~~`);
      case 'code':
        if (node.querySelector('a[href], *|*:not(span, em, strong, b, i, a)')) return generic();
        return wrapped(node, to, look, text => {
          const tick = text.includes('`') ? '``' : '`';
          return text && tick + text + tick;
        });
      case 'img': {
        const alt = (node.getAttribute('alt') || '').replace(/\s+/g, ' ').trim();
        if (!alt || !shown) return;
        const source = node.currentSrc || node.src;
        return put(to, `![${alt}]${/^https?:/.test(source) ? `(${absolute(source)})` : ''}`);
      }
      case 'iframe': {
        const { width, height } = node.getBoundingClientRect();
        if (!shown || width < 10 || height < 10) return;
        apart(to, 1);
        const label = (node.title || node.name || '').replace(/\s+/g, ' ').trim();
        const source = /^https?:/.test(node.src) ? `(${absolute(node.src)})` : '';
        put(to, `[frame${label && `: ${label}`}]${source}`);
        return apart(to, 1);
      }
      case 'a': {
        const link = target(node);
        if (!link) return generic();
        // Around a whole card: its heading is the link, and the rest stays as it is.
        if (!to.flat && node.querySelector(HEADINGS)) {
          look.link = link;
          return generic();
        }
        const label = node.getAttribute('aria-label') || node.title || '';
        const beside = /^inline-/.test(style.display);
        if (isBlock) apart(to, 1);
        else if (beside) to.space = true;
        wrapped(node, to, look, text => {
          text = text || (shown ? label.replace(/\s+/g, ' ').trim() : '');
          return text && `[${text}](${link})`;
        });
        if (isBlock) apart(to, 1);
        else if (beside) to.space = true;
        return;
      }
    }
    return generic();
  };

  const read = (node, without) => {
    const to = sheet(false);
    const { visibility, whiteSpace } = styleOf(node);
    const look = {
      shown: visibility === 'visible',
      lines: /^(pre|break-spaces)/.test(whiteSpace),
      without: '',
    };
    if (node === body) all(inside(node), to, { ...look, without });
    else visit(node, to, look);
    return to.text;
  };
  // Every match, in the shadow trees a page leaves open as well.
  const matches = (root, wanted) => {
    const found = [...root.querySelectorAll(wanted)];
    for (const each of root.querySelectorAll('*')) {
      if (each.shadowRoot) found.push(...matches(each.shadowRoot, wanted));
    }
    return found;
  };
  const answer = content => ({ ...page, content: content.toWellFormed() });

  if (selector !== null) {
    let found;
    try {
      found = matches(document, selector);
    } catch {
      return { not: 'selector' };
    }
    const node = found.find(isDrawn) || found[0];
    if (!node) return { not: 'found' };
    return answer(format === 'html' ? node.outerHTML : read(node, ''));
  }
  // The answer to a request that was no page: text, data, a feed.
  if (!/html/.test(page.content_type)) {
    return answer(
      body.localName === 'body' ? body.innerText : new XMLSerializer().serializeToString(document),
    );
  }
  if (mainOnly) {
    const mains = matches(document, 'main, [role=main]').filter(isDrawn);
    const articles = matches(document, 'article').filter(isDrawn);
    const subject = mains[0] || (articles.length === 1 ? articles[0] : null);
    if (subject) {
      const to = sheet(false);
      all(inside(subject), to, { shown: true, without: 'nav' });
      if (to.text) return answer(format === 'html' ? subject.outerHTML : to.text);
    }
    if (format === 'html') return answer(body.outerHTML);
    return answer(read(body, 'all') || read(body, ''));
  }
  if (format !== 'html') return answer(read(body, ''));
  const type = document.doctype ? `${new XMLSerializer().serializeToString(document.doctype)}\n` : '';
  return answer(type + document.documentElement.outerHTML);
})
