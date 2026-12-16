import { useState, useRef } from 'react';
import { useT } from '../utils/i18n';
import { boardEnabled, boardsReadOnly, boardsText, resolveBoardsText } from '../utils/deckBoards';

export default function DeckBoardsEditor({ deck, onSaved, onBusyChange }) {
  const { t } = useT();
  const [text, setText] = useState(() => boardsText(deck));
  const [sideboard, setSideboard] = useState(() => boardEnabled(deck, 'sideboard'));
  const [maybeboard, setMaybeboard] = useState(() => boardEnabled(deck, 'maybeboard'));
  const [busy, setBusy] = useState(false);
  const [errors, setErrors] = useState([]);
  const [message, setMessage] = useState('');
  const saving = useRef(false);
  const readOnly = boardsReadOnly(deck);
  const save = async () => {
    if (saving.current || readOnly) return;
    saving.current = true;
    setBusy(true);
    onBusyChange(true);
    setErrors([]);
    setMessage('');
    try {
      const resolved = await resolveBoardsText(text, deck, async (name) => {
        const response = await fetch(`/api/search?name=${encodeURIComponent(name)}&scope=collection`);
        if (!response.ok) throw new Error(t('deck.errSearch'));
        const rows = await response.json();
        if (!Array.isArray(rows)) throw new Error(t('deck.errSearch'));
        return rows;
      });
      if (resolved.errors.length) { setErrors(resolved.errors); return; }
      const response = await fetch(`/api/decks/${deck.id}/boards`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ ...resolved.boards, sideboard_enabled: sideboard, maybeboard_enabled: maybeboard }),
      });
      if (!response.ok) {
        const data = await response.json().catch(() => ({}));
        throw new Error(data.error || t('deck.errUpdate'));
      }
      setMessage(t('deck.updated'));
      await onSaved();
    } catch (error) {
      setErrors([{ message: error.message || t('deck.errUpdate') }]);
    } finally {
      saving.current = false;
      setBusy(false);
      onBusyChange(false);
    }
  };
  return (
    <section className="deck-text-editor" aria-label={t('deck.editCards')}>
      <p className="deck-text-help" id="deck-text-help">{t(readOnly ? 'deck.boardsReadOnly' : 'deck.textHelp')}</p>
      <fieldset disabled={busy || readOnly} className="deck-board-options">
        <legend>{t('deck.optionalBoards')}</legend>
        <label><input type="checkbox" checked={sideboard} onChange={e => setSideboard(e.target.checked)} /> {t('deck.sideboard')}</label>
        <label><input type="checkbox" checked={maybeboard} onChange={e => setMaybeboard(e.target.checked)} /> {t('deck.maybeboard')}</label>
      </fieldset>
      <p className="deck-text-help">{t('deck.boardsRetained')}</p>
      <label htmlFor="deck-text">{t('deck.decklistText')}</label>
      <textarea id="deck-text" value={text} onChange={e => { setText(e.target.value); setErrors([]); setMessage(''); }}
        rows={15} spellCheck={false} disabled={busy || readOnly} aria-describedby="deck-text-help"
        aria-invalid={errors.length > 0} />
      {errors.length > 0 && <div role="alert" className="deck-text-errors">
        <p>{t('deck.textNotSaved')}</p>
        <ul>{errors.map((error, i) => <li key={i}>{error.message || t(`deck.textError.${error.reason}`, { line: error.line, name: error.name })}</li>)}</ul>
      </div>}
      {message && <p role="status">{message}</p>}
      <button type="button" className="btn btn-primary" onClick={save} disabled={busy || readOnly}>
        {t(busy ? 'deck.savingBoards' : 'deck.saveBoards')}
      </button>
    </section>
  );
}
