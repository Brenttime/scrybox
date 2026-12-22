/* Shared by search and set galleries. Keep the raw printing all the way from
 * the tile to the dialog: names (and even oracle IDs) aren't printing IDs. */
const LocalCardDetail = (() => {
  'use strict';

  // The portal rewrites quoted root paths, not relative paths. Resolve them
  // against this script, never the current page (which can be /sets/CODE).
  const base = new URL('.', document.currentScript.src);
  const sprite = new URL('card-icons.svg', base);
  const quoted = value => JSON.stringify(String(value));
  const printsQuery = name => `!${quoted(name)} unique:prints include:extras`;
  const key = c => c.id || `${c.set}/${c.collector_number}/${c.lang}`;
  const code = c => String(c.set || '').toUpperCase();
  const number = c => c.collector_number != null && c.collector_number !== '' ? `#${c.collector_number}` : '';
  const list = value => Array.isArray(value) ? value : [];
  const join = (items, separator = ' ') => items.filter(Boolean).join(separator);
  const titleCase = word => word ? word[0].toUpperCase() + word.slice(1) : '';

  function localSearch(q) {
    const url = new URL(base);
    url.searchParams.set('q', q);
    return url.href;
  }

  function webURL(value) {
    if (typeof value !== 'string' || !value.trim()) return null;
    try {
      const url = new URL(value, base);
      if (url.protocol === 'https:' || url.protocol === 'http:') return url;
    } catch { /* Malformed card data isn't a usable link. */ }
    return null;
  }

  function el(tag, cls, text) {
    const node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text != null) node.textContent = text;
    return node;
  }

  function link(label, href, cls) {
    const a = el('a', cls, label);
    a.href = href;
    if (a.origin !== location.origin) {
      a.target = '_blank';
      a.rel = 'noopener noreferrer';
    }
    return a;
  }

  function button(label, cls, action) {
    const b = el('button', cls, label);
    b.type = 'button';
    b.addEventListener('click', action);
    return b;
  }

  function icon(id) {
    const ns = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(ns, 'svg');
    const use = document.createElementNS(ns, 'use');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('viewBox', '0 0 24 24');
    use.setAttribute('href', `${sprite}#${id}`);
    svg.append(use);
    return svg;
  }

  // --- Tiles and images -----------------------------------------------------
  function imageURL(card, size) {
    const images = card.image_uris || card.image_url;
    const src = images?.[size] || (size === 'normal' && card.image_url);
    return webURL(src)?.href;
  }

  function art(card, { thumbnail = false, fullSize = false } = {}) {
    const face = list(card.card_faces)[0] || card;
    const sizes = thumbnail && !fullSize ? ['small', 'normal', 'large', 'png'] : ['normal', 'large', 'png', 'small'];
    const sources = sizes.map(size => imageURL(card, size) || imageURL(face, size)).filter(Boolean);
    const empty = () => {
      const box = el('span', 'card-empty');
      box.append(el('span', 'ce-code', join([code(card), number(card)])),
        el('span', 'ce-name', card.name), el('small', '', 'Card art unavailable'));
      return box;
    };
    if (!sources.length) return empty();
    const img = el('img', thumbnail ? 'card' : 'scd-image');
    img.alt = card.name || 'Card art';
    img.decoding = 'async';
    img.referrerPolicy = 'no-referrer';
    if (thumbnail) {
      img.loading = 'lazy';
      img.title = img.alt;
      img.width = 245;
      img.height = 341;
    }
    img.onerror = () => {
      if (sources.length) img.src = sources.shift();
      else img.replaceWith(empty());
    };
    img.src = sources.shift();
    return img;
  }

  // The compact local index normally stores only small/normal. These other
  // sizes share the same face, UUID and version on Scryfall's image CDN.
  function downloadURL(card, size) {
    const supplied = imageURL(card, size);
    if (supplied) return supplied;
    const url = webURL(imageURL(card, 'normal') || imageURL(card, 'small'));
    if (url?.origin !== 'https://cards.scryfall.io' ||
        !/^\/(normal|small|large)\/(front|back)\/.+\.jpg$/.test(url.pathname)) return null;
    url.pathname = url.pathname.replace(/^\/\w+\//, `/${size}/`);
    if (size === 'png') url.pathname = url.pathname.replace(/\.jpg$/, '.png');
    return url.href;
  }

  // Keep the actual link for middle clicks, modifiers and the context menu.
  function onPlainClick(anchor, activate) {
    anchor.addEventListener('click', event => {
      if (event.defaultPrevented || event.button !== 0 || event.ctrlKey || event.metaKey ||
          event.shiftKey || event.altKey || !dialog.showModal) return;
      event.preventDefault();
      activate();
    });
  }

  function tile(card, { fullSize = false } = {}) {
    const a = link('', localSearch(quoted(card.name)), 'card-grid-item-card');
    a.setAttribute('aria-label', join([card.name, card.type_line, code(card), number(card)], ' — '));
    a.setAttribute('aria-haspopup', 'dialog');
    a.append(art(card, { thumbnail: true, fullSize }));
    onPlainClick(a, () => open(card, a));
    return a;
  }

  // --- Oracle text ---------------------------------------------------------
  const manaColors = { W: '#f8f5d3', U: '#c0d8ea', B: '#bcb1ab', R: '#ee9576', G: '#a3c095' };

  function symbol(token) {
    const parts = token.toUpperCase().split('/');
    const coin = el('span', 'scd-mana');
    coin.title = `{${token}}`;
    coin.setAttribute('role', 'img');
    coin.setAttribute('aria-label', coin.title);
    const colors = parts.map(p => manaColors[p] || '#cec8c1');
    coin.style.background = parts.length === 1 ? colors[0] :
      `linear-gradient(135deg,${colors[0]} 50%,${colors[1]} 50%)`;
    for (const p of parts) {
      const glyph = el('span');
      if (/^[WUBRGCTQP]$/.test(p)) glyph.append(icon(`mana-${p}`));
      else glyph.textContent = p === 'S' ? '❄' : p;
      coin.append(glyph);
    }
    return coin;
  }

  function withMana(text) {
    const fragment = document.createDocumentFragment();
    for (const part of String(text).split(/(\{[\w/+−-]{1,8}\})/g)) {
      if (part) fragment.append(part.startsWith('{') && part.endsWith('}') ? symbol(part.slice(1, -1)) : part);
    }
    return fragment;
  }

  function stats(face) {
    return join([
      face.power != null && face.toughness != null && `${face.power}/${face.toughness}`,
      face.loyalty != null && `Loyalty: ${face.loyalty}`,
      face.defense != null && `Defense: ${face.defense}`,
    ], ' · ');
  }

  const formats = [
    ['standard', 'Standard'], ['alchemy', 'Alchemy'],
    ['pioneer', 'Pioneer'], ['historic', 'Historic'],
    ['modern', 'Modern'], ['brawl', 'Brawl'],
    ['legacy', 'Legacy'], ['competitivebrawl', 'Comp. Brawl'],
    ['vintage', 'Vintage'], ['timeless', 'Timeless'],
    ['commander', 'Commander'], ['pauper', 'Pauper'],
    ['oathbreaker', 'Oathbreaker'], ['penny', 'Penny'],
  ];

  function rules(card) {
    const panel = el('section', 'scd-rules');
    const faces = list(card.card_faces);
    for (const face of faces.length ? faces : [card]) {
      const name = el('h2', 'scd-line scd-name', face.name || card.name);
      if (face.mana_cost) name.append(' ', withMana(face.mana_cost));
      panel.append(name);
      if (face.type_line) panel.append(el('div', 'scd-line', face.type_line));
      if (face.oracle_text) {
        const oracle = el('div', 'scd-line');
        for (const line of face.oracle_text.split(/\n+/)) {
          const p = el('p');
          p.append(withMana(line));
          oracle.append(p);
        }
        panel.append(oracle);
      }
      if (face.flavor_text) panel.append(el('div', 'scd-line scd-flavor', face.flavor_text));
      if (stats(face)) panel.append(el('div', 'scd-line scd-stats', stats(face)));
    }
    const artists = el('div', 'scd-line scd-artist', 'Illustrated by ');
    const names = new Set(faces.map(face => face.artist).filter(Boolean));
    if (!names.size && card.artist) names.add(card.artist);
    for (const name of names) {
      if (artists.childElementCount) artists.append(' & ');
      artists.append(link(name, localSearch(`a:${quoted(name)}`)));
    }
    if (names.size) panel.append(artists);

    const legal = el('ul', 'scd-legality');
    const legacy = String(card.legal || '').split(',').map(s => s.trim());
    for (const [id, label] of formats) {
      const state = card.legalities?.[id] || (legacy.includes(id) ? 'legal' : '');
      if (!['legal', 'not_legal', 'banned', 'restricted'].includes(state)) continue;
      const row = el('li');
      row.append(el('span', `scd-${state}`, state.replace('_', ' ')), label);
      legal.append(row);
    }
    if (legal.childElementCount) panel.append(legal);
    return panel;
  }

  // --- Printing information and prices -------------------------------------
  const languages = {
    en: 'English', ja: 'Japanese', de: 'German', es: 'Spanish', fr: 'French',
    it: 'Italian', pt: 'Portuguese', ru: 'Russian', ko: 'Korean', la: 'Latin',
    zhs: 'Simplified Chinese', zht: 'Traditional Chinese', grc: 'Ancient Greek',
    he: 'Hebrew', ar: 'Arabic', sa: 'Sanskrit', ph: 'Phyrexian', qya: 'Quenya',
  };

  function setInfo(card, printRows) {
    const box = el('div', 'scd-info');
    const set = code(card);
    const title = join([card.set_name, set && `(${set})`]);
    const header = /^[A-Z0-9]+$/.test(set)
      ? link('', new URL(`sets/${set.toLowerCase()}`, base), 'scd-set') : el('div', 'scd-set');
    const details = el('div', '', title);
    const rarity = card.rarity === 'mythic' ? 'Mythic Rare' : titleCase(card.rarity);
    const language = Object.hasOwn(languages, card.lang) ? languages[card.lang] : card.lang;
    const finishes = list(card.finishes).map(titleCase).join('/');
    details.append(el('small', '', join([number(card), rarity, language, finishes], ' · ')));
    header.append(icon('cards'), details);
    box.append(header);
    if (card.lang) box.append(el('span', 'scd-lang', card.lang));

    const parts = list(card.all_parts).filter(part => part?.name && (!part.id || part.id !== card.id));
    if (parts.length) {
      const related = el('section', 'scd-parts');
      related.append(el('h3', 'scd-bar', 'Faces, tokens, & other parts'));
      for (const part of parts) {
        const type = part.component === 'token' && !/token$/i.test(part.name) ? 'Token' : '';
        // all_parts usually provides just a name and UUID. Use the actual
        // printing when it also appears in our local list, never guess a set.
        const match = printRows.get(part.id);
        const ref = match?.card || part;
        const label = join([join([part.name, type]), join([code(ref), number(ref)])], ', ');
        const a = link(label, localSearch(printsQuery(part.name)), 'scd-part');
        if (match) onPlainClick(a, () => {
          const choice = match.row.querySelector('button');
          choice.focus({ preventScroll: true });
          choice.click();
          revealPrint(match.row);
        });
        related.append(a);
      }
      box.append(related);
    }
    return box;
  }

  function price(card, field) {
    const value = card.prices?.[field];
    if (value == null || !/^\d+(\.\d+)?$/.test(value) || !Number.isFinite(Number(value))) return '';
    const prefix = field.startsWith('usd') ? '$' : field.startsWith('eur') ? '€' : '';
    const foil = field.endsWith('_foil') || field.endsWith('_etched');
    return `${foil ? '✶ ' : ''}${prefix}${Number(value).toFixed(2)}`;
  }

  function priceCell(card, currency) {
    const cell = el('td', `scd-${currency}`);
    const field = [currency, `${currency}_foil`, `${currency}_etched`].find(k => price(card, k));
    if (field) {
      cell.textContent = price(card, field);
      if (field !== currency) cell.title = field.endsWith('_etched') ? 'Etched foil' : 'Foil';
    }
    return cell;
  }

  // --- Toolbox, shops and data ---------------------------------------------
  function group(heading) {
    const section = el('section', 'scd-group');
    section.append(el('h3', '', heading));
    return section;
  }

  function action(group, glyph, label, href, color = '', amount = '') {
    if (!href) return;
    const item = link(label, href, `scd-action ${color}`);
    item.prepend(icon(glyph));
    if (amount) item.append(el('span', 'scd-amount', amount));
    group.append(item);
  }

  function toolbox(card) {
    const tools = group('Toolbox');
    const name = encodeURIComponent(card.name);
    const tcg = 'https://www.tcgplayer.com/search/';
    action(tools, 'cards', 'TCGplayer articles about this card', `${tcg}articles?productLineName=magic&q=${name}`, 'scd-usd');
    action(tools, 'cards', 'TCGplayer decks with this card', `${tcg}decks?productLineName=magic&q=${name}`, 'scd-usd');
    action(tools, 'cup', 'Search MTGTop8 for this card', `https://www.mtgtop8.com/search?MD_check=1&SB_check=1&cards=${name}`);
    action(tools, 'target', 'Moxfield decks with this card', `https://www.moxfield.com/decks/public?filter=${name}`);
    if (card.oracle_id) action(tools, 'deck', 'Archidekt decks with this card',
      `https://archidekt.com/search/decks?oracleCardUid=${encodeURIComponent(card.oracle_id)}`);
    action(tools, 'crown', 'Card analysis on EDHREC', `https://edhrec.com/route/?cc=${name}`);
    if (card.id) action(tools, 'cube', 'Card stats on Cube Cobra', `https://cubecobra.com/tool/card/${encodeURIComponent(card.id)}`);
    action(tools, 'book', 'Search for card name on MTG Wiki', `https://mtg.wiki/page/Special:Search?search=${name}`);
    if (card.set && number(card)) action(tools, 'tag', 'Open on Scryfall Tagger',
      `https://tagger.scryfall.com/card/${encodeURIComponent(card.set)}/${encodeURIComponent(card.collector_number)}`);
    return tools;
  }

  function shops(card) {
    const buy = group('Buy this card');
    const hasId = value => /^[1-9]\d*$/.test(value);
    const finishes = list(card.finishes);
    const name = encodeURIComponent(card.name);
    const tcg = hasId(card.tcgplayer_id) && `https://www.tcgplayer.com/product/${card.tcgplayer_id}`;
    const market = hasId(card.cardmarket_id) && `https://www.cardmarket.com/en/Magic/Products?idProduct=${card.cardmarket_id}`;
    const normal = !finishes.length || finishes.includes('nonfoil');
    if (tcg) {
      if (normal || price(card, 'usd')) action(buy, 'cards', 'Buy on TCGplayer', tcg, 'scd-usd', price(card, 'usd'));
      if (finishes.includes('foil') || price(card, 'usd_foil')) action(buy, 'cards', 'Buy foil on TCGplayer',
        `${tcg}?Printing=Foil`, 'scd-usd', price(card, 'usd_foil'));
      if (finishes.includes('etched') || price(card, 'usd_etched')) action(buy, 'cards', 'Buy etched on TCGplayer',
        `${tcg}?Printing=Foil%20Etched`, 'scd-usd', price(card, 'usd_etched'));
    } else if (card.name) {
      action(buy, 'cards', 'Search TCGplayer', `https://www.tcgplayer.com/search/magic/product?q=${name}`, 'scd-usd');
    }
    if (market) {
      if (normal || price(card, 'eur')) action(buy, 'market', 'Buy on Cardmarket', market, 'scd-eur', price(card, 'eur'));
      if (finishes.includes('foil') || price(card, 'eur_foil')) action(buy, 'market', 'Buy foil on Cardmarket',
        `${market}&isFoil=Y`, 'scd-eur', price(card, 'eur_foil'));
    } else if (card.name) {
      action(buy, 'market', 'Search Cardmarket', `https://www.cardmarket.com/en/Magic/Products/Search?searchString=${name}`, 'scd-eur');
    }
    if (hasId(card.mtgo_id)) action(buy, 'gem', 'Buy on Cardhoarder', `https://www.cardhoarder.com/cards/${card.mtgo_id}`,
      'scd-tix', price(card, 'tix'));
    return buy;
  }

  function cardText(card) {
    const faces = list(card.card_faces);
    return (faces.length ? faces : [card]).map(face => join([
      join([face.name, face.mana_cost]), face.type_line, face.oracle_text, stats(face),
    ], '\n')).join('\n\n//\n\n');
  }

  function copyButton(label, glyph, getText) {
    const b = button(label, 'scd-action', async () => {
      const text = getText();
      try {
        await navigator.clipboard.writeText(text);
      } catch {
        // HTTP LANs have no Clipboard API. A modal makes the rest of the
        // document inert, so selection has to happen *inside* the dialog.
        if (!b.isConnected || !dialog.open) return;
        const field = el('textarea', 'scd-copy');
        field.readOnly = true;
        field.setAttribute('aria-label', 'Select and copy card data');
        field.value = text;
        b.after(field);
        field.focus({ preventScroll: true });
        field.select();
        let copied = false;
        try { copied = document.execCommand('copy'); } catch { /* Manual copy below. */ }
        if (!copied) {
          feedback.textContent = 'Copy the selected text with Ctrl+C or ⌘C.';
          field.classList.add('scd-manual');
          field.scrollIntoView({ block: 'nearest' });
          field.onblur = () => { field.remove(); feedback.textContent = ''; };
          return;
        }
        field.remove();
        b.focus({ preventScroll: true });
      }
      if (b.isConnected && dialog.open) feedback.textContent = `${label} copied.`;
    });
    b.prepend(icon(glyph));
    return b;
  }

  function dataGroup(card, image) {
    const data = group('Images and data');
    action(data, 'file', 'Download PNG image', downloadURL(image, 'png'));
    action(data, 'picture', 'Download art crop', downloadURL(image, 'art_crop'));
    data.append(copyButton('Copy-pasteable text', 'text', () => cardText(card)),
      copyButton('Copy-pasteable JSON', 'json', () => JSON.stringify(card, null, 2)));
    const contact = new URL('https://scryfall.com/contact');
    contact.searchParams.set('topic', 'card');
    if (card.id) contact.searchParams.set('card_id', card.id);
    action(data, 'alert', 'Report card issue', contact);
    const original = webURL(card.scryfall_uri);
    if (original?.origin === 'https://scryfall.com') action(data, 'external', 'View on Scryfall', original);
    else if (card.set && number(card)) action(data, 'external', 'View on Scryfall',
      `https://scryfall.com/card/${encodeURIComponent(card.set)}/${encodeURIComponent(card.collector_number)}`);
    data.append(feedback);
    return data;
  }

  // --- Dialog shell --------------------------------------------------------
  // Native showModal supplies focus containment, inert background and Escape.
  // Keep the print table mounted when switching: its scroll and focus are
  // independent of the selected card, its face, and the main scroll area.
  const dialog = el('dialog', 'scd');
  const close = button('×', 'scd-close', () => dialog.close());
  close.setAttribute('aria-label', 'Close card details');
  close.autofocus = true;
  const scroller = el('div', 'scd-body');
  scroller.tabIndex = 0;
  scroller.setAttribute('role', 'region');
  scroller.setAttribute('aria-label', 'Card details');
  const layout = el('div', 'scd-layout');
  const stage = el('div', 'scd-stage');
  const center = el('div', 'scd-center');
  const meta = el('div', 'scd-meta');
  const info = el('div');
  const prints = el('section', 'scd-prints');
  const windowed = el('div', 'scd-print-window');
  const table = el('table');
  table.setAttribute('aria-label', 'Printings');
  table.setAttribute('aria-description', 'Use the up and down arrows to move between printings and Enter to select.');
  const headings = table.createTHead().insertRow();
  for (const text of ['Prints', 'USD', 'EUR', 'TIX']) headings.append(el('th', '', text));
  const rows = table.createTBody();
  const progress = el('div', 'scd-progress');
  progress.setAttribute('role', 'status');
  const allPrints = link('View all prints →', base, 'scd-all');
  const lower = el('div', 'scd-lower');
  const actions = el('div', 'scd-actions');
  const feedback = el('div', 'scd-feedback');
  feedback.setAttribute('role', 'status');
  const announcement = el('div', 'vh');
  announcement.setAttribute('role', 'status');

  windowed.append(table);
  prints.append(windowed, progress, allPrints);
  meta.append(info, prints);
  layout.append(stage, center, meta);
  lower.append(actions);
  scroller.append(layout, lower);
  dialog.append(close, announcement, scroller);
  document.body.append(dialog);

  let session = null;
  // Native backdrop events target the dialog itself, as does its empty
  // header. Don't dismiss for a click inside or a drag that began inside.
  function onBackdrop(event) {
    if (event.target !== dialog) return false;
    const rect = dialog.getBoundingClientRect();
    return event.clientX < rect.left || event.clientX >= rect.right ||
      event.clientY < rect.top || event.clientY >= rect.bottom;
  }
  let outside = false;
  dialog.addEventListener('pointerdown', event => { outside = onBackdrop(event); });
  dialog.addEventListener('click', event => {
    if (outside && onBackdrop(event)) dialog.close();
  });
  dialog.addEventListener('close', () => {
    if (dialog.open || !session) return;
    const { request, opener, x, y } = session;
    request.abort();
    session = null;
    progress.replaceChildren();
    rows.replaceChildren();
    stage.replaceChildren();
    info.replaceChildren();
    center.replaceChildren();
    actions.replaceChildren();
    document.documentElement.classList.remove('scd-open');
    opener.focus({ preventScroll: true });
    window.scrollTo(x, y);
  });

  function select(card) {
    session.selected = card;
    const label = join([card.name, code(card), number(card)]);
    dialog.setAttribute('aria-label', label);
    announcement.textContent = label;
    feedback.textContent = '';
    info.replaceChildren(setInfo(card, session.printRows));
    center.replaceChildren(rules(card));

    // Split/adventure cards have multiple text faces but only one image.
    const faces = list(card.card_faces);
    const hasArt = face => face.image_uris?.normal || face.image_url || face.image_uris?.large ||
      face.image_uris?.png || face.image_uris?.small;
    const front = faces[0] && hasArt(faces[0]) ? faces[0] : card;
    const images = [front, ...faces.slice(1).filter(hasArt)];
    let index = 0;
    stage.replaceChildren(art(images[index]));
    actions.replaceChildren(toolbox(card), shops(card), dataGroup(card, images[index]));
    if (images.length > 1) {
      const flip = button('Turn over', 'scd-action scd-flip', () => {
        index = (index + 1) % images.length;
        const face = images[index];
        stage.firstElementChild.replaceWith(art(face));
        actions.lastElementChild.replaceWith(dataGroup(card, face));
        feedback.textContent = '';
        announcement.textContent = face.name;
        flip.setAttribute('aria-pressed', String(index !== 0));
      });
      flip.prepend(icon('flip'));
      flip.setAttribute('aria-pressed', 'false');
      stage.append(flip);
    }
  }

  // A single tab stop keeps the links below reachable even for basic lands.
  rows.addEventListener('keydown', event => {
    if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    const row = event.target.closest('tr');
    if (!row) return;
    let next;
    switch (event.key) {
      case 'ArrowUp': next = row.previousElementSibling; break;
      case 'ArrowDown': next = row.nextElementSibling; break;
      case 'Home': next = rows.firstElementChild; break;
      case 'End': next = rows.lastElementChild; break;
      default: return;
    }
    event.preventDefault();
    next?.querySelector('button').focus();
  });

  function revealPrint(row) {
    // Scroll only this list, never the whole page or the outer dialog.
    if (windowed.scrollHeight <= windowed.clientHeight) return;
    const offset = row.getBoundingClientRect().top - windowed.getBoundingClientRect().top;
    windowed.scrollTop += offset - windowed.clientHeight / 2;
  }

  function markPrint(row, active) {
    if (active) row.setAttribute('aria-current', 'true');
    else row.removeAttribute('aria-current');
    const choice = row.querySelector('button');
    choice.tabIndex = active ? 0 : -1;
    choice.setAttribute('aria-pressed', String(active));
  }

  function renderPrints(cards) {
    const fragment = document.createDocumentFragment();
    session.printRows.clear();
    let current;
    for (const card of cards) {
      const row = el('tr');
      const label = el('td');
      const name = join([card.set_name || code(card), number(card)]);
      const choice = el('button', 'scd-choice', name || card.name);
      choice.type = 'button';
      choice.title = join([code(card), number(card), card.lang, card.released_at], ' · ');
      const star = el('span', 'scd-star', '★');
      star.setAttribute('aria-hidden', 'true');
      star.dataset.rarity = card.rarity || '';
      choice.prepend(star);
      label.append(choice);
      row.append(label, priceCell(card, 'usd'), priceCell(card, 'eur'), priceCell(card, 'tix'));
      session.printRows.set(key(card), { card, row });
      if (key(session.selected) === key(card)) current = row;
      markPrint(row, current === row);
      row.addEventListener('click', event => {
        if (current === row) return;
        markPrint(current, false);
        current = row;
        markPrint(row, true);
        select(card);
        if (event.detail && matchMedia('(max-width: 965px)').matches) {
          close.focus({ preventScroll: true });
          scroller.scrollTop = 0;
        } else {
          choice.focus({ preventScroll: true });
        }
      });
      fragment.append(row);
    }
    const hadFocus = rows.contains(document.activeElement);
    rows.replaceChildren(fragment);
    if (hadFocus) current.querySelector('button').focus({ preventScroll: true });
    revealPrint(current);
  }

  async function loadPrints(view) {
    const { original, request } = view;
    const url = new URL('api/cards/search', base);
    url.search = new URLSearchParams({ q: printsQuery(original.name), limit: '500', order: 'released', dir: 'desc' });
    const matches = new Map();
    progress.textContent = 'Loading prints…';
    try {
      // A basic land can span multiple pages. Never follow a next_page URL
      // from the payload, and never assume the clicked row is on page one.
      let count = 0;
      for (let page = 1; ; page++) {
        url.searchParams.set('page', page);
        const response = await fetch(url.href, { signal: request.signal, headers: { Accept: 'application/json' } });
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        const result = await response.json();
        if (view !== session || !dialog.open) return;
        if (!Array.isArray(result.data)) throw new Error('Invalid search result');
        for (const c of result.data) {
          if (!c?.name) continue;
          if (original.oracle_id ? c.oracle_id !== original.oracle_id : c.name !== original.name) continue;
          matches.set(key(c), c);
        }
        count += result.data.length;
        if (!result.has_more || count >= result.total_cards) break;
        if (!result.data.length || page >= 100) throw new Error('Incomplete search result');
      }
      progress.textContent = matches.size ? '' : 'No matching prints found in the local index.';
    } catch {
      if (view !== session || !dialog.open) return;
      progress.replaceChildren('Could not load all prints. ', button('Retry', '', () => loadPrints(view)));
    }
    // A retry can finish after the user chose another partial result. Keep
    // both the original tile and that active printing, even on failure.
    matches.set(key(view.original), view.original);
    matches.set(key(view.selected), view.selected);
    renderPrints(matches.values());
    if (list(view.selected.all_parts).length) {
      const focused = info.contains(document.activeElement) ? document.activeElement.href : null;
      info.replaceChildren(setInfo(view.selected, view.printRows));
      if (focused) Array.from(info.querySelectorAll('a')).find(a => a.href === focused)?.focus({ preventScroll: true });
    }
  }

  function open(card, opener) {
    if (dialog.open) return;
    session?.request.abort();
    session = {
      original: card, opener, x: window.scrollX, y: window.scrollY,
      request: new AbortController(), printRows: new Map(),
    };
    allPrints.href = localSearch(printsQuery(card.name));
    progress.textContent = '';
    select(card);
    renderPrints([card]);
    document.documentElement.classList.add('scd-open');
    dialog.showModal();
    scroller.scrollTop = 0;
    loadPrints(session);
  }

  return { tile, get isOpen() { return dialog.open; } };
})();
