// What guise asks of an element, run in its isolated world, where the page cannot see it.
// `this` is the element, or the document when one is looked for. An answer with `not` says
// why the element is not ready yet; one with `refused`, why it never will be.
async function (op, args) {
  const el = this;
  const up = node => node.parentNode || node.host;
  const within = (outer, node) => {
    for (; node; node = up(node)) if (node === outer) return true;
    return false;
  };
  // Every match, in the shadow trees a page leaves open as well.
  const all = (root, selector) => {
    const found = [...root.querySelectorAll(selector)];
    for (const each of root.querySelectorAll('*')) {
      if (each.shadowRoot) found.push(...all(each.shadowRoot, selector));
    }
    return found;
  };
  // The boxes an element is drawn in, each with the element that has it: its own, or
  // those of what it holds when it has none (`display: contents`, a link around a float).
  const boxes = node => {
    if (!node.isConnected || getComputedStyle(node).display === 'none') return [];
    if (node.checkVisibility({ visibilityProperty: true })) {
      const own = [...node.getClientRects()].filter(r => r.width > 0 && r.height > 0);
      if (own.length) return own.map(rect => ({ node, rect }));
    }
    return [...node.children].flatMap(boxes);
  };
  const short = (text, most) => {
    text = String(text).replace(/\s+/g, ' ').trim();
    return text.length > most ? text.slice(0, most) + '…' : text;
  };
  const describe = node => {
    const said = ['id', 'type', 'name', 'role', 'aria-label', 'class']
      .filter(name => node.getAttribute(name))
      .slice(0, 3)
      .map(name => ` ${name}="${short(node.getAttribute(name), 40)}"`);
    const text = node.matches('input, textarea, select') ? '' : short(node.textContent, 40);
    return `<${node.localName}${said.join('')}>${text}`;
  };
  const enabled = node => !node.matches(':disabled') && !node.closest('[aria-disabled="true"]');
  // Whether a click at a point would arrive at the element. Returns what is there instead.
  const inTheWay = (node, x, y) => {
    for (;;) {
      const root = node.getRootNode();
      const top = root.elementFromPoint(x, y);
      if (!top) return 'nothing';
      const label = top.closest('label');
      if (!within(node, top) && !(label && label.control === node)) return describe(top);
      if (!root.host) return null;
      node = root.host;
    }
  };
  const moment = () => new Promise(done => {
    requestAnimationFrame(() => done());
    setTimeout(done, 100);
  });
  // A label stands for the field it names.
  const field = el.localName === 'label' && el.control ? el.control : el;
  const TEXT = ['text', 'search', 'url', 'tel', 'email', 'password', 'number'];
  const SET = ['date', 'time', 'datetime-local', 'month', 'week', 'color', 'range'];
  const kind = () => {
    if (field.localName === 'input' && field.type === 'file') return 'files';
    if (field.localName === 'select') return 'select';
    if (field.localName === 'textarea' || field.isContentEditable) return 'lines';
    if (field.localName !== 'input') return null;
    return TEXT.includes(field.type) ? 'line' : SET.includes(field.type) ? 'set' : null;
  };
  const changed = () => {
    field.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    field.dispatchEvent(new Event('change', { bubbles: true }));
  };

  if (op === 'find') {
    const found = all(document, args.selector);
    return found.find(each => boxes(each).length) || found[0] || null;
  }
  if (op === 'count') return all(document, args.selector).length;
  if (op === 'field') return field;
  if (op === 'frames') return all(document, 'iframe, frame').length;

  if (op === 'look') {
    if (!el.isConnected) return { gone: true };
    return boxes(el).length ? { what: describe(el) } : { not: 'is not visible' };
  }

  // Finds a place on the element that takes a click, once it is in view and holds still.
  // `as` names the use when that is not a click: `text` to be filled, `select` to be
  // chosen from, `files` to be given files. Those a field takes wherever it is; pages
  // hide it more often than not. Anything else is to open a file chooser when clicked.
  if (op === 'aim') {
    if (!el.isConnected) return { gone: true };
    const what = describe(el);
    const is = args.as ? kind() : null;
    if (args.as === 'select' && is !== 'select') {
      return { what, refused: 'is not a drop-down list (`<select>`): click it instead' };
    }
    if (args.as === 'text' && is === 'files') {
      return { what, refused: 'takes files: give it some with `upload`' };
    }
    if (args.as === 'text' && is === 'select') {
      return { what, refused: 'is a drop-down list: choose from it with `select`' };
    }
    const direct = args.as === 'files' && is === 'files';
    if (direct && field.webkitdirectory) {
      return { what, refused: 'takes a whole folder, which cannot be given to it' };
    }
    if (direct && args.count > 1 && !field.multiple) {
      return { what, refused: `takes one file, not ${args.count}` };
    }
    if (args.as === 'text' && !is) {
      return { what, refused: 'is not a field that takes text' };
    }
    const [drawn] = boxes(el);
    if (!enabled(field)) return { what, not: 'is disabled' };
    if (!drawn) return direct ? { what, kind: is } : { what, not: 'is not visible' };
    if (args.as === 'text' && field.readOnly) return { what, not: 'is read-only' };

    // Just enough at first; other ways when something is in front of it there.
    if (args.turn === 0) drawn.node.scrollIntoViewIfNeeded(true);
    else {
      const block = ['center', 'end', 'start'][(args.turn - 1) % 3];
      drawn.node.scrollIntoView({ block, inline: 'center', behavior: 'instant' });
    }
    if (args.as !== 'files' && (is === 'set' || is === 'select')) return { what, kind: is };

    const before = drawn.node.getBoundingClientRect();
    await moment();
    await moment();
    const after = drawn.node.getBoundingClientRect();
    const moved = ['x', 'y', 'width', 'height'].some(k => Math.abs(before[k] - after[k]) > 0.5);
    if (moved) return { what, not: 'is moving' };

    let blocker = null;
    for (const { rect } of boxes(el)) {
      const left = Math.max(rect.left, 0), right = Math.min(rect.right, innerWidth);
      const top = Math.max(rect.top, 0), bottom = Math.min(rect.bottom, innerHeight);
      if (right - left < 1 || bottom - top < 1) continue;
      const rest = [0.5, 0.15, 0.85];
      const places = [args.at, ...rest.flatMap(v => rest.map(u => [u, v]))];
      for (const [u, v] of places) {
        const x = left + u * (right - left), y = top + v * (bottom - top);
        const other = inTheWay(el, x, y);
        if (!other) return { what, kind: is, x, y };
        blocker = blocker || other;
      }
    }
    if (direct) return { what, kind: is };
    return { what, not: blocker ? `is covered by ${blocker}` : 'is outside the window' };
  }

  // Whether a place on the element still takes a click.
  if (op === 'at') {
    if (!el.isConnected) return { gone: true };
    const other = inTheWay(el, args.x, args.y);
    return other ? { not: `is covered by ${other}` } : { x: args.x, y: args.y };
  }

  // `this` is an `<iframe>`: where a place in its document is in the one around it.
  if (op === 'through') {
    const rect = el.getBoundingClientRect(), style = getComputedStyle(el);
    const scaleX = rect.width / el.offsetWidth || 1, scaleY = rect.height / el.offsetHeight || 1;
    const x = rect.left + (el.clientLeft + parseFloat(style.paddingLeft) + args.x) * scaleX;
    const y = rect.top + (el.clientTop + parseFloat(style.paddingTop) + args.y) * scaleY;
    if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) {
      return { not: 'is outside the window' };
    }
    const other = inTheWay(el, x, y);
    return other ? { not: `is covered by ${other}` } : { x, y };
  }

  // Readies a field that was clicked: it has the focus, and what is in it is selected.
  if (op === 'begin') {
    const focused = () => {
      const active = field.getRootNode().activeElement;
      return active && (within(field, active) || within(active, field) && active.isContentEditable);
    };
    if (!focused()) field.focus();
    if (!focused()) return { refused: 'does not take the focus' };
    if (field.isContentEditable) getSelection().selectAllChildren(field);
    else field.select();
    return { empty: field.isContentEditable ? !field.textContent : !field.value };
  }

  if (op === 'value') {
    if (field.type === 'password') return null;
    return field.isContentEditable ? field.innerText : field.value;
  }

  // Fields with a picker of their own: the value is set, and the page told as a picker does.
  if (op === 'set') {
    const old = field.value;
    field.focus();
    field.value = args.text;
    const taken = field.type === 'range' ? Number(field.value) === Number(args.text)
      : field.type === 'color' ? field.value.toLowerCase() === args.text.toLowerCase()
      : field.value !== '' || args.text === '';
    if (!taken) {
      field.value = old;
      const like = {
        date: '2026-01-31', time: '13:45', 'datetime-local': '2026-01-31T13:45',
        month: '2026-01', week: '2026-W05', color: '#1a2b3c',
        range: `a number from ${field.min || 0} to ${field.max || 100}` + (field.step ? ` in steps of ${field.step}` : ''),
      }[field.type];
      return { refused: `does not take \`${short(args.text, 40)}\`: a ${field.type} field wants ${field.type === 'range' ? like : 'a value like ' + like}` };
    }
    if (field.value !== old) changed();
    return {};
  }

  if (op === 'choose') {
    const same = text => text.replace(/\s+/g, ' ').trim();
    const options = [...field.options];
    if (args.options.length > 1 && !field.multiple) {
      return { refused: `takes one option, not ${args.options.length}` };
    }
    const chosen = [];
    for (const wanted of args.options) {
      const option = options.find(o => o.value === wanted) || options.find(o => same(o.label) === same(wanted));
      if (!option) {
        const names = options.slice(0, 20).map(o => `\`${short(o.label, 40)}\``).join(', ');
        const more = options.length > 20 ? ` and ${options.length - 20} more` : '';
        return { refused: `has no option \`${short(wanted, 40)}\`; it has ${names || 'none'}${more}` };
      }
      if (option.disabled || option.parentNode.disabled) {
        return { refused: `does not let \`${short(option.label, 40)}\` be chosen: it is disabled` };
      }
      chosen.push(option);
    }
    field.focus();
    const old = options.map(o => o.selected).join();
    if (field.multiple) for (const option of options) option.selected = chosen.includes(option);
    else chosen[0].selected = true;
    if (options.map(o => o.selected).join() !== old) changed();
    return { chosen: chosen.map(o => same(o.label)) };
  }
}
