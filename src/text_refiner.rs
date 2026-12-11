//! Deterministic sentence refiner: filler/stutter removal, smart punctuation, and contextual points.

use std::collections::HashSet;

const FILLER_TOKENS: &[&str] = &["um", "umm", "ummm", "uh", "uhh", "uhhh", "er", "erm", "ah", "ahh", "hmm"];

const STUTTER_WORDS: &[&str] = &[
    "i", "the", "a", "an", "to", "and", "or", "but", "in", "on", "of", "is", "it", "that",
    "this", "we", "you", "they", "he", "she", "was", "are", "for", "with", "like", "so", "just",
    "really",
];

const INTRO_ADVERBS: &[&str] = &[
    "However",
    "Therefore",
    "Meanwhile",
    "Furthermore",
    "Additionally",
    "Actually",
    "Honestly",
    "Basically",
    "For example",
    "For instance",
    "In fact",
    "Otherwise",
    "Finally",
];

const QUESTION_STARTERS: &[&str] = &[
    "what", "why", "when", "where", "who", "whom", "whose", "which", "how",
    "can you", "can we", "could you", "could we", "would you", "would it", "should we", "should i",
    "do you", "does it", "does that", "did you", "did it", "is it", "is there", "are you",
    "are there", "will you", "will it", "have you", "has it",
];

pub fn clean_asr_artifacts(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let mut s = text.trim().to_string();
    while s.contains(",,") {
        s = s.replace(",,", ",");
    }
    // Collapse accidental double periods while preserving ellipsis
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '.' && i + 1 < chars.len() && chars[i + 1] == '.' {
            if i + 2 < chars.len() && chars[i + 2] == '.' {
                out.push_str("...");
                i += 3;
                continue;
            }
            out.push('.');
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn remove_fillers_and_stutters(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    // Strip isolated hesitation crutches like ", you know," or leading "you know, "
    let mut s = text.trim().to_string();
    for crutch in [", you know,", ", i mean,", ", sort of,", ", kind of,"] {
        s = replace_ci(&s, crutch, ",");
    }
    for lead in ["you know, ", "i mean, ", "so like, ", "um like, "] {
        if s.to_lowercase().starts_with(lead) {
            s = s[lead.len()..].to_string();
        }
    }

    let raw_words: Vec<&str> = s.split_whitespace().collect();
    let mut filtered: Vec<String> = Vec::with_capacity(raw_words.len());
    for w in raw_words {
        let core = w.trim_matches(|c: char| ",.;:!?".contains(c));
        let core_low = core.to_lowercase();
        if FILLER_TOKENS.contains(&core_low.as_str()) {
            // Preserve trailing sentence punctuation if a filler sat right before '.'
            if let Some(last_p) = w.chars().last().filter(|c| ".!?".contains(*c)) {
                if let Some(prev) = filtered.last_mut() {
                    if !prev.ends_with(|c: char| ".!?".contains(c)) {
                        prev.push(last_p);
                    }
                }
            }
            continue;
        }
        if let Some(prev) = filtered.last() {
            let prev_core = prev.trim_matches(|c: char| ",.;:!?".contains(c)).to_lowercase();
            if prev_core == core_low
                && STUTTER_WORDS.contains(&core_low.as_str())
                && !prev.ends_with(|c: char| ",.;:!?".contains(c))
            {
                continue;
            }
        }
        filtered.push(w.to_string());
    }

    let mut res = filtered.join(" ");
    for p in [" ,", " .", " ?", " !", " ;", " :"] {
        res = res.replace(p, p.trim());
    }
    res.trim_start_matches(|c: char| ",.;: ".contains(c)).to_string()
}

pub fn apply_spoken_formatting_cues(text: &str) -> String {
    let mut s = text.to_string();
    for (cue, sym) in [
        (" new paragraph.", "\n\n"),
        (" new paragraph", "\n\n"),
        (" new line.", "\n"),
        (" next line.", "\n"),
        (" new line", "\n"),
        (" next line", "\n"),
        (" question mark.", "?"),
        (" question mark", "?"),
        (" exclamation mark.", "!"),
        (" exclamation point.", "!"),
        (" exclamation mark", "!"),
        (" exclamation point", "!"),
        (" full stop.", "."),
        (" full stop", "."),
        (" comma.", ","),
        (" comma", ","),
    ] {
        s = replace_ci(&s, cue, sym);
    }
    s.lines()
        .map(|ln| ln.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

pub fn format_dictated_points(text: &str) -> String {
    if text.is_empty() || text.contains('\n') {
        return text.to_string();
    }

    // 1. Explicit markers: "Point one ... Point two ...", "Step 1 ... Step 2 ...", "Number one ..."
    if let Some(formatted) = try_split_explicit_markers(text) {
        return formatted;
    }

    // 2. Sequential ordinals: "First ... Second ... Third ..." or "First. ... Next. ... Finally. ..."
    if let Some(formatted) = try_split_ordinals(text) {
        return formatted;
    }

    // 3. List introducers: "Here are three improvements: faster waves, quiet boost, and smart points."
    if let Some(formatted) = try_split_list_introducer(text) {
        return formatted;
    }

    text.to_string()
}

fn try_split_explicit_markers(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let mut hits: Vec<(usize, usize)> = Vec::new();

    for kw in ["point ", "step ", "number ", "bullet "] {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(kw) {
            let abs = search_from + pos;
            let at_boundary = abs == 0 || matches!(lower.as_bytes()[abs - 1], b' ' | b'.' | b'!' | b'?' | b':');
            let after_kw = abs + kw.len();
            if at_boundary && after_kw < lower.len() {
                let rest = &lower[after_kw..];
                for num_tok in ["one", "two", "three", "four", "five", "six", "1", "2", "3", "4", "5", "6"] {
                    if rest.starts_with(num_tok) {
                        let mut end = after_kw + num_tok.len();
                        let ok_after = end >= lower.len()
                            || matches!(lower.as_bytes()[end], b' ' | b':' | b',' | b'.' | b'-');
                        if ok_after {
                            while end < text.len()
                                && matches!(text.as_bytes()[end], b' ' | b':' | b',' | b'.' | b'-')
                            {
                                end += 1;
                            }
                            hits.push((abs, end));
                            break;
                        }
                    }
                }
            }
            search_from = abs + kw.len();
        }
    }
    hits.sort_by_key(|h| h.0);
    if hits.len() < 2 {
        return None;
    }
    build_numbered_from_spans(text, &hits)
}

fn try_split_ordinals(text: &str) -> Option<String> {
    let sentences = split_sentence_spans(text);
    if sentences.len() < 2 {
        return None;
    }

    let first_ords = ["first", "firstly"];
    let follow_ords = [
        "second", "secondly", "third", "thirdly", "fourth", "fifth",
        "next", "then", "additionally", "finally", "lastly",
    ];
    let noun_clashes = ["time", "day", "place", "hand", "floor", "class", "person"];

    let mut matched: Vec<(usize, String)> = Vec::new();
    for (idx, (_, seg)) in sentences.iter().enumerate() {
        let trimmed = seg.trim();
        let low = trimmed.to_lowercase();
        let candidates: &[&str] = if matched.is_empty() {
            &first_ords
        } else {
            &follow_ords
        };
        for &kw in candidates {
            if low.starts_with(kw) {
                let after = &trimmed[kw.len()..];
                let has_punct = after.starts_with(',') || after.starts_with('.') || after.starts_with(':') || after.starts_with('-');
                let after_clean = after.trim_start_matches(|c: char| " ,.:-".contains(c));
                let next_word = after_clean
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_lowercase();
                if !after.is_empty()
                    && (after.starts_with(' ') || has_punct)
                    && (has_punct || !noun_clashes.contains(&next_word.as_str()))
                    && !after_clean.is_empty()
                {
                    matched.push((idx, after_clean.to_string()));
                    break;
                }
            }
        }
    }
    if matched.len() < 2 {
        return None;
    }

    let first_sent_idx = matched[0].0;
    let mut out_lines = Vec::new();
    if first_sent_idx > 0 {
        let prefix = sentences[..first_sent_idx]
            .iter()
            .map(|(_, s)| s.trim())
            .collect::<Vec<_>>()
            .join(" ");
        if !prefix.is_empty() {
            out_lines.push(prefix);
        }
    }
    for (n, (_, body)) in matched.iter().enumerate() {
        let clean = body.trim_matches(|c: char| " ,.;:-".contains(c));
        if !clean.is_empty() {
            out_lines.push(format!("{}. {}", n + 1, capitalize_first(clean, false)));
        }
    }
    if out_lines.len() >= 2 {
        Some(out_lines.join("\n"))
    } else {
        None
    }
}

fn try_split_list_introducer(text: &str) -> Option<String> {
    let low = text.to_lowercase();
    let has_trigger = ["here are", "following", "there are", "we have", "i have", "i need", "we need"]
        .iter()
        .any(|t| low.contains(t));
    let has_noun = ["points", "things", "reasons", "steps", "improvements", "issues", "items", "changes", "tasks", "ideas", "fixes"]
        .iter()
        .any(|n| low.contains(n));
    if !has_trigger || !has_noun {
        return None;
    }

    let sep_pos = text.find(':').or_else(|| text.find('.'))?;
    let head = text[..sep_pos].trim_matches(|c: char| " ,.;:-".contains(c));
    let rest = text[sep_pos + 1..].trim();
    if head.is_empty() || rest.is_empty() || head.split_whitespace().count() > 14 {
        return None;
    }

    let sent_items: Vec<String> = rest
        .split(['.', '!', '?'])
        .map(|s| s.trim_matches(|c: char| " ,.;:-".contains(c)).to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if sent_items.len() >= 2 {
        let mut lines = vec![format!("{head}:")];
        for (i, it) in sent_items.iter().enumerate() {
            lines.push(format!("{}. {}", i + 1, capitalize_first(it, false)));
        }
        return Some(lines.join("\n"));
    }

    let comma_normalized = replace_ci(rest, ", and ", ", ");
    let comma_normalized = replace_ci(&comma_normalized, " and ", ", ");
    let items: Vec<String> = comma_normalized
        .split(',')
        .map(|s| s.trim_matches(|c: char| " ,.;:-".contains(c)).to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if items.len() >= 2 && items.iter().all(|it| it.split_whitespace().count() <= 10) {
        let mut lines = vec![format!("{head}:")];
        for (i, it) in items.iter().enumerate() {
            lines.push(format!("{}. {}", i + 1, capitalize_first(it, false)));
        }
        return Some(lines.join("\n"));
    }
    None
}

fn split_sentence_spans(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'.' | b'!' | b'?') {
            // Keep "First. Next..." intact if single word before dot + space
            let look_ahead = i + 1 < bytes.len() && bytes[i + 1] == b' ';
            if look_ahead {
                let seg = &text[start..=i];
                let word_count = seg.trim_matches('.').split_whitespace().count();
                let low = seg.trim_matches(|c: char| ".!? ".contains(c)).to_lowercase();
                let is_single_ord = word_count == 1
                    && matches!(
                        low.as_str(),
                        "first" | "second" | "third" | "fourth" | "fifth" | "next" | "finally" | "lastly"
                    );
                if !is_single_ord {
                    out.push((start, seg.trim().to_string()));
                    start = i + 2;
                    while start < bytes.len() && bytes[start] == b' ' {
                        start += 1;
                    }
                    i = start;
                    continue;
                }
            }
        }
        i += 1;
    }
    if start < text.len() {
        let rem = text[start..].trim();
        if !rem.is_empty() {
            out.push((start, rem.to_string()));
        }
    }
    out
}

fn build_numbered_from_spans(text: &str, hits: &[(usize, usize)]) -> Option<String> {
    let prefix = text[..hits[0].0].trim_matches(|c: char| " ,.;:-".contains(c));
    let mut lines = Vec::new();
    if !prefix.is_empty() {
        let p = if prefix.ends_with(['.', '!', '?', ':']) {
            prefix.to_string()
        } else {
            format!("{prefix}.")
        };
        lines.push(p);
    }
    for (idx, h) in hits.iter().enumerate() {
        let end = if idx + 1 < hits.len() { hits[idx + 1].0 } else { text.len() };
        let body = text[h.1..end].trim_matches(|c: char| " ,.;:-".contains(c));
        if !body.is_empty() {
            lines.push(format!("{}. {}", idx + 1, capitalize_first(body, false)));
        }
    }
    if lines.len() >= 2 {
        Some(lines.join("\n"))
    } else {
        None
    }
}

fn capitalize_first(s: &str, preserve_first: bool) -> String {
    if s.is_empty() || preserve_first {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut done = false;
    for ch in s.chars() {
        if !done && ch.is_alphabetic() {
            if ch.is_lowercase() {
                for u in ch.to_uppercase() {
                    out.push(u);
                }
            } else {
                out.push(ch);
            }
            done = true;
        } else {
            if !done && !ch.is_whitespace() && !"\"'([-".contains(ch) {
                done = true;
            }
            out.push(ch);
        }
    }
    out
}

fn fix_standalone_i(s: &str) -> String {
    let words: Vec<&str> = s.split(' ').collect();
    words
        .into_iter()
        .map(|w| match w {
            "i" => "I".to_string(),
            "i'm" => "I'm".to_string(),
            "i've" => "I've".to_string(),
            "i'll" => "I'll".to_string(),
            "i'd" => "I'd".to_string(),
            "i." => "I.".to_string(),
            "i," => "I,".to_string(),
            "i?" => "I?".to_string(),
            _ => w.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn punctuate_single_line(
    line: &str,
    preserve_tokens: &HashSet<String>,
    auto_capitalize: bool,
) -> String {
    let mut s = fix_standalone_i(line.trim());
    if s.is_empty() {
        return String::new();
    }

    // Intro adverb comma
    for adv in INTRO_ADVERBS {
        let pat_space = format!("{adv} ");
        if s.len() > pat_space.len() && s[..pat_space.len()].eq_ignore_ascii_case(&pat_space) {
            s = format!("{}, {}", &s[..adv.len()], &s[adv.len() + 1..]);
        }
    }

    // Coordinating conjunction comma in long sentences (>=4 words before + clause after)
    for conj in [" and ", " but ", " so "] {
        if let Some(pos) = s.to_lowercase().find(conj) {
            let before = &s[..pos];
            let after = &s[pos + conj.len()..];
            let first_after = after.split_whitespace().next().unwrap_or("").to_lowercase();
            let is_subj = matches!(
                first_after.as_str(),
                "i" | "we" | "you" | "they" | "he" | "she" | "it" | "this" | "that" | "there"
            );
            if before.split_whitespace().count() >= 4
                && is_subj
                && !before.ends_with(',')
                && !before.ends_with('.')
            {
                s = format!("{before},{conj}{after}");
            }
        }
    }

    // Split on . ! ? and capitalize/punctuate each sentence
    let mut rebuilt = Vec::new();
    let mut seg_start = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'.' | b'!' | b'?') {
            let seg = s[seg_start..i].trim();
            let delim = s[i..=i].to_string();
            i += 1;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            seg_start = i;
            if !seg.is_empty() {
                rebuilt.push(finalize_sentence_segment(seg, &delim, preserve_tokens, auto_capitalize));
            }
        } else {
            i += 1;
        }
    }
    if seg_start < s.len() {
        let seg = s[seg_start..].trim();
        if !seg.is_empty() {
            rebuilt.push(finalize_sentence_segment(seg, "", preserve_tokens, auto_capitalize));
        }
    }
    rebuilt.join(" ")
}

fn finalize_sentence_segment(
    seg: &str,
    delim: &str,
    preserve_tokens: &HashSet<String>,
    auto_capitalize: bool,
) -> String {
    let first_tok = seg
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| ".,!?;:\"'".contains(c));
    let preserve_first = !auto_capitalize || preserve_tokens.contains(first_tok);
    let cased = capitalize_first(seg, preserve_first);

    let low = cased.to_lowercase();
    let is_excl = low.starts_with("what a ") || low.starts_with("what an ") || low.starts_with("how to ") || low.starts_with("how nice ");
    let is_q = !is_excl
        && QUESTION_STARTERS.iter().any(|q| {
            low == *q || low.starts_with(&format!("{q} "))
        });

    let final_delim = if is_q && (delim.is_empty() || delim == ".") {
        "?"
    } else if delim.is_empty() {
        if cased.ends_with(':') { "" } else { "." }
    } else {
        delim
    };
    format!("{cased}{final_delim}")
}

pub fn refine_sentence(
    text: &str,
    remove_fillers: bool,
    smart_punctuation: bool,
    auto_capitalize: bool,
    preserve_tokens: &HashSet<String>,
) -> String {
    refine_sentence_with_options(
        text,
        remove_fillers,
        smart_punctuation,
        smart_punctuation,
        auto_capitalize,
        preserve_tokens,
    )
}

pub fn refine_sentence_with_options(
    text: &str,
    remove_fillers: bool,
    smart_punctuation: bool,
    allow_points: bool,
    auto_capitalize: bool,
    preserve_tokens: &HashSet<String>,
) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let mut s = text.trim().to_string();
    if remove_fillers {
        s = remove_fillers_and_stutters(&s);
    }
    if smart_punctuation {
        s = apply_spoken_formatting_cues(&s);
        if allow_points {
            s = format_dictated_points(&s);
        }

        let mut lines = Vec::new();
        for ln in s.split('\n') {
            let trimmed = ln.trim();
            if trimmed.is_empty() {
                lines.push(String::new());
                continue;
            }
            if let Some(dot) = trimmed.find(". ") {
                let num_part = &trimmed[..dot];
                if !num_part.is_empty() && num_part.chars().all(|c| c.is_ascii_digit()) {
                    let body = punctuate_single_line(&trimmed[dot + 2..], preserve_tokens, auto_capitalize);
                    lines.push(format!("{num_part}. {body}"));
                    continue;
                }
            }
            lines.push(punctuate_single_line(trimmed, preserve_tokens, auto_capitalize));
        }
        s = lines.join("\n");
    }

    for tok in preserve_tokens {
        if !tok.is_empty() {
            s = replace_word_ci(&s, tok, tok);
        }
    }
    s.trim().to_string()
}

fn replace_ci(haystack: &str, needle: &str, repl: &str) -> String {
    let low_h = haystack.to_lowercase();
    let low_n = needle.to_lowercase();
    if low_n.is_empty() {
        return haystack.to_string();
    }
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while let Some(pos) = low_h[i..].find(&low_n) {
        let abs = i + pos;
        out.push_str(&haystack[i..abs]);
        out.push_str(repl);
        i = abs + needle.len();
    }
    out.push_str(&haystack[i..]);
    out
}

fn replace_word_ci(haystack: &str, word: &str, repl: &str) -> String {
    let low_h = haystack.to_lowercase();
    let low_w = word.to_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while let Some(pos) = low_h[i..].find(&low_w) {
        let abs = i + pos;
        let end = abs + low_w.len();
        let left_ok = abs == 0 || !haystack[..abs].chars().last().unwrap().is_alphanumeric();
        let right_ok = end >= haystack.len() || !haystack[end..].chars().next().unwrap().is_alphanumeric();
        out.push_str(&haystack[i..abs]);
        if left_ok && right_ok {
            out.push_str(repl);
        } else {
            out.push_str(&haystack[abs..end]);
        }
        i = end;
    }
    out.push_str(&haystack[i..]);
    out
}
