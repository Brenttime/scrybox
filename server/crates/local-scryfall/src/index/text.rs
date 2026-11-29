/// Remove balanced-parenthesis runs (reminder text) from oracle text before
/// indexing, matching Scryfall's oracle-word index behaviour (proven with
/// o:draw: cards whose only 'draw' sits in a (…) reminder are excluded).
pub fn strip_paren_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0u32;
    for ch in s.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {
                if depth == 0 {
                    out.push(ch);
                }
            }
        }
    }
    out
}
/// Split on non-ascii-alphanumeric bytes (input assumed lowercased).
pub fn for_each_token<'a, F>(s: &'a str, min: usize, f: &mut F)
where
    F: FnMut(&'a str),
{
    let b = s.as_bytes();
    let mut start: Option<usize> = None;
    for i in 0..b.len() {
        if b[i].is_ascii_alphanumeric() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(st) = start {
            if i - st >= min {
                f(&s[st..i]);
            }
            start = None;
        }
    }
    if let Some(st) = start {
        if b.len() - st >= min {
            f(&s[st..]);
        }
    }
}

pub fn tokenize(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for_each_token(s, 2, &mut |t| out.push(t));
    out
}

/// Pack coloured pip counts from a raw `mana_cost` ("{W}{U}{W/U}" -> w=2,u=2)
/// into 4 bits per colour (order w,u,b,r,g). Hybrids/phyrexians count 1 pip
/// for each colour letter (matches Scryfall devotion rules).
pub fn pip_pack(mana_cost: &str) -> u32 {
    let mut p = [0u32; 5];
    for grp in mana_cost.split('}') {
        let g = grp.trim_start_matches('{');
        if g.is_empty() {
            continue;
        }
        // a symbol may contain digits (2/G) or hybrid slashes; only the
        // colour letters matter, 'p' (phyrexian marker) does not add a pip.
        for c in g
            .chars()
            .filter(|c| c.is_ascii_alphabetic() && *c != 'p')
            .map(|c| c.to_ascii_lowercase())
        {
            let b = match c {
                'w' => 0,
                'u' => 1,
                'b' => 2,
                'r' => 3,
                'g' => 4,
                _ => continue,
            };
            p[b] += 1;
        }
    }
    let mut out = 0u32;
    for (i, v) in p.iter().enumerate() {
        out |= (*v).min(15) << (i * 4);
    }
    out
}
