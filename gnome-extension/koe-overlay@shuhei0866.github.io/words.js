// How the recognized text is split and shortened for display. No Shell imports,
// so this also runs in plain gjs or node.

const MAX_FIXES = 4; // shown at once; a long dictation can have many more
const LONG_HEARD = 70;
const LONG_FINAL = 68;
const CONTEXT = 8; // characters kept around a corrected word in a long text

const segmenter = new Intl.Segmenter('ja', {granularity: 'word'});

const count = text => [...text].length;

/** Split text for display: a word keeps the particles and endings after it. */
export function phrases(text) {
    const out = [];
    for (const {segment} of segmenter.segment(text.replace(/\s+/g, ' ').trim())) {
        const last = out.at(-1);
        const kana = /^[ぁ-ん、。！？]+$/.test(segment);
        const joins = last !== undefined && (
            /^[\s、。！？,.!?]+$/.test(segment) ||
            (!/[、。！？\s]$/.test(last) && (
                (kana && last.length + segment.length <= 9) ||
                /^[ぁ-ん]$/.test(last) ||
                (/[ァ-ヶー]$/.test(last) && /^[ァ-ヶー]+$/.test(segment)))));
        if (joins)
            out[out.length - 1] += segment;
        else
            out.push(segment);
    }
    return out;
}

/** The first whole phrases of `list`, about `max` characters and at least one. */
function upTo(list, max) {
    let length = 0;
    return list.filter((phrase, i) => (length += count(phrase)) <= max || i === 0);
}

const head = (text, max) => upTo(phrases(text), max);
const tail = (text, max) => upTo(phrases(text).reverse(), max).reverse();

const chunks = list => list.map(text => ({text}));
const OMITTED = {text: '…', omitted: true};

/** What to show while the heard text is being tidied. */
export function heardEntries(text) {
    if (count(text) <= LONG_HEARD)
        return {entries: chunks(phrases(text)), long: false};
    return {
        entries: [...chunks(head(text, 24)), OMITTED, ...chunks(tail(text, 32))],
        long: true,
    };
}

/** Keep the new words and the first others; the rest becomes plain text. */
function limit(segments) {
    const fixes = segments.filter(s => s.heard);
    const shown = new Set([...fixes.filter(s => s.learned), ...fixes].slice(0, MAX_FIXES));
    const out = [];
    for (const s of segments) {
        if (shown.has(s))
            out.push(s);
        else if (out.length && !out.at(-1).heard)
            out.at(-1).text += s.text;
        else
            out.push({text: s.text, heard: '', learned: false});
    }
    return out;
}

/**
 * What to show when words were corrected. `segments` are {text, heard, learned}
 * in order; `heard` is empty for text that is not a corrected word. A long text
 * is folded around the corrected words.
 */
export function finalEntries(segments) {
    const shown = limit(segments);
    const long = shown.reduce((sum, s) => sum + count(s.text), 0) > LONG_FINAL;
    const entries = [];
    shown.forEach((segment, i) => {
        if (segment.heard) {
            entries.push({text: segment.heard, fix: segment});
            return;
        }
        // Text before the first fix keeps its end, text after the last its start.
        const start = i > 0;
        const end = i < shown.length - 1;
        const kept = CONTEXT * (Number(start) + Number(end));
        if (!long || count(segment.text) <= kept + 4) {
            entries.push(...chunks(phrases(segment.text)));
            return;
        }
        if (start)
            entries.push(...chunks(head(segment.text, CONTEXT)));
        entries.push(OMITTED);
        if (end)
            entries.push(...chunks(tail(segment.text, CONTEXT)));
    });
    return {entries, long};
}
