//! Phonetic encoder and SSD-backed slow-speech word completion predictor.

use crate::binary_store::BinaryStore;
use std::collections::{HashMap, HashSet};

const CORE_LEXICON: &str = "
the be to of and a in that have i it for not on with he as you do at this but his by from they we say her she or an will my one all would there their what so up out if about who get which go me when make can like time no just him know take people into year your good some could them see other than then now look only come its over think also back after use two how our work first well way even new want because any these give day most us
is are was were been being am has had did does doing having made said went got came took saw knew thought found gave told felt became left put meant kept let began seemed helped talked turned started showed heard played ran moved lived believed held brought happened wrote provided sat stood lost paid met included continued set learned changed led understood watched followed stopped created spoke read allowed added spent grew opened walked won offered remembered loved considered appeared bought waited served died sent expected built stayed fell cut reached killed remained suggested raised passed sold required reported decided pulled
about above across actually add address after again against age ago agree ahead air all almost alone along already also although always am among amount an and another answer any anyone anything anyway anywhere appear apply approach area argue arm around arrive art article as ask assume at attack attention attorney audience author authority available avoid away baby back bad bag ball bank bar base be beat beautiful because become bed before begin behavior behind believe benefit best better between beyond big bill billion bit black blood blue board body book born both box boy break bring brother budget build building business but buy by call camera campaign can cancer candidate capital car card care career carry case catch cause cell center central century certain certainly chair challenge chance change character charge check child choice choose church citizen city civil claim class clear clearly close coach cold collection college color come commercial common community company compare computer concern condition conference congress consider consumer contain continue control cost could country couple course court cover create crime cultural culture cup current customer cut dark data daughter day dead deal death debate decade decide decision deep defense degree democrat democratic describe design despite detail determine develop development die difference different difficult dinner direction director discover discuss discussion disease do doctor dog door down draw dream drive drop drug during each early east easy eat economic economy edge education effect effort eight either election else employee end energy enjoy enough enter entire environment environmental especially establish even evening event ever every everybody everyone everything evidence exactly example executive exist expect experience expert explain eye face fact factor fail fall family far fast father fear federal feel feeling few field fight figure fill film final finally financial find fine finger finish fire firm first fish five floor fly focus follow food foot for force foreign forget form former forward four free friend from front full fund future game garden gas general generation get girl give glass go goal good government great green ground group grow growth guess gun guy hair half hand hang happen happy hard have he head health hear heart heat heavy help her here herself high him himself his history hit hold home hope hospital hot hotel hour house how however huge human hundred husband idea identify if image imagine impact important improve in include including increase indeed indicate individual industry information inside instead institution interest interesting international interview into investment involve issue it item its itself job join just keep key kid kill kind kitchen know knowledge land language large last late later laugh law lawyer lay lead leader learn least leave left leg legal less let letter level lie life light like likely line list listen little live local long look lose loss lot love low machine magazine main maintain major majority make man manage management manager many market marriage material matter may maybe me mean measure media medical meet meeting member memory mention message method middle might military million mind minute miss mission model modern moment money month more morning most mother mouth move movement movie mr mrs much music must my myself name nation national natural nature near nearly necessary need network never new news newspaper next nice night no none nor north not note nothing notice now number occur of off offer office officer official often oh oil ok old on once one only onto open operation opportunity option or order organization other others our out outside over own owner page pain painting paper parent part participant particular particularly partner party pass past patient pattern pay peace people per perform performance perhaps period person personal phone physical pick picture piece place plan plant play player pm point police policy political politics poor popular population position positive possible power practice prepare present president pressure pretty prevent price private probably problem process produce product production professional professor program project property protect prove provide public pull purpose push put quality question quickly quite race radio raise range rate rather reach read ready real reality realize really reason receive recent recently recognize record red reduce reflect region relate relationship religious remain remember remove report represent republican require research resource respond response responsibility rest result return reveal rich right rise risk road rock role room rule run safe same save say scene school science scientist score sea season seat second section security see seek seem sell send senior sense series serious serve service set seven several shake share she shoot short shot should shoulder show side sign significant similar simple simply since sing single sister sit site situation six size skill skin small smile so social society soldier some somebody someone something sometimes son song soon sort sound source south southern space speak special specific speech spend sport spring staff stage stand standard star start state statement station stay step still stock stop store story strategy street strong structure student study stuff style subject success successful such suddenly suffer suggest summer support sure surface system table take talk task tax teach teacher team technology television tell ten tend term test than thank that the their them themselves then theory there these they thing think third this those though thought thousand threat three through throughout throw thus time to today together tonight too top total tough toward town trade traditional training travel treat tree trial trip trouble true truth try turn tv two type under understand unit until up upon us use usually value various very victim view violence visit voice vote wait walk wall want war watch water way we weapon wear week weight well west western what whatever when where whether which while white who whole whom whose why wide wife will win wind window wish with within without woman wonder word work worker world worry would write writer wrong yard yeah year yes yet you young your yourself
algorithm analytics api app architecture async auth authentication automate automatic backend benchmark binary browser buffer build byte cache callback canvas capture cli client cloud cluster code commit compile component config configuration container context controller database debug deploy dictionary diff docker documentation endpoint engine environment error event feature file filter framework frontend function git github graph handler hash hook host html http https icon index inference inject injection input install interface json keyboard keyterm latency launch lexicon listener local localhost log logic loop markdown memory menu metadata method mic microphone model module monitor mouse native network neural node numpy onnx overlay package parameter parse parser password patch path payload performance permission personal personalize pipeline plugin pointer policy popup predict prediction preference process profile project prompt protocol python query queue readme refactor registry render repo repository request response retry route router runtime schema script sdk search security segment server service session settings setup shell shortcut signal slider socket software sounddevice speech sqlite stack start startup state status stream streaming string struct structure studio style subagent submit subtitle summary sync syntax system table target template terminal test thread threshold timer toast toggle token tokenizer toolbar tooltip trace track tracker transcript transcription transcribe trigger tuple typing ui update upload user username utility vad validate validation variable vector venv version video view virtual voice volume watcher wav waveform webhook widget window windows wispr workflow workspace wrapper write yaml
tomorrow yesterday today morning afternoon evening tonight weekend weekday schedule calendar reminder deadline meeting appointment agenda summary action follow update review feedback approve confirm cancel reschedule postpone apologize appreciate congratulations welcome hello goodbye please thanks thank you everyone everybody anybody nobody someone anyone everything anything nothing somewhere anywhere nowhere definitely probably possibly certainly obviously actually basically essentially literally practically virtually apparently supposedly fortunately unfortunately especially particularly specifically generally typically normally usually frequently occasionally rarely seldom
info app doc docs dev pro pic pics auto demo intro repo spec specs sync tech temp text todo chat mail tab tabs mic cam vid vids env var vars arg args
";

pub fn build_base_frequency_table() -> HashMap<String, u32> {
    let tokens: Vec<&str> = CORE_LEXICON.split_whitespace().collect();
    let total = tokens.len() as u32;
    let mut freq = HashMap::new();
    for (idx, tok) in tokens.iter().enumerate() {
        let w = tok.trim().to_lowercase();
        if !w.is_empty() && !freq.contains_key(&w) {
            freq.insert(w, (total.saturating_sub(idx as u32) + 20).max(10));
        }
    }
    freq
}

pub fn phonetic_code(text: &str) -> String {
    let words: Vec<String> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    if words.is_empty() {
        return String::new();
    }

    let mut out = Vec::new();
    for w in words {
        let mut s = w;
        if s.starts_with("kn") {
            s = format!("n{}", &s[2..]);
        } else if s.starts_with("wr") {
            s = format!("r{}", &s[2..]);
        } else if s.starts_with("wh") {
            s = format!("w{}", &s[2..]);
        } else if s.starts_with("ps") {
            s = format!("s{}", &s[2..]);
        } else if s.starts_with("pn") {
            s = format!("n{}", &s[2..]);
        }

        s = s
            .replace("ph", "f")
            .replace("qu", "kw")
            .replace("ck", "k")
            .replace("tch", "C")
            .replace("ch", "C")
            .replace("sh", "S")
            .replace("th", "T")
            .replace("dg", "J")
            .replace("gh", "");

        // c before e/i/y -> s, else k
        let chars: Vec<char> = s.chars().collect();
        let mut norm = String::with_capacity(chars.len());
        for i in 0..chars.len() {
            let ch = chars[i];
            let nxt = chars.get(i + 1).copied();
            match ch {
                'c' => {
                    if matches!(nxt, Some('e' | 'i' | 'y')) {
                        norm.push('s');
                    } else {
                        norm.push('k');
                    }
                }
                'g' => {
                    if matches!(nxt, Some('e' | 'i' | 'y')) {
                        norm.push('j');
                    } else {
                        norm.push('g');
                    }
                }
                'x' => norm.push_str("ks"),
                'z' => norm.push('s'),
                'q' => norm.push('k'),
                other => norm.push(other),
            }
        }

        // Collapse consecutive repeated chars
        let mut collapsed = String::with_capacity(norm.len());
        let mut prev: Option<char> = None;
        for ch in norm.chars() {
            if Some(ch) != prev {
                collapsed.push(ch);
                prev = Some(ch);
            }
        }
        if collapsed.is_empty() {
            continue;
        }

        let mut code = String::new();
        for (idx, ch) in collapsed.chars().enumerate() {
            let low = ch.to_ascii_lowercase();
            let is_vowel = matches!(low, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
            if idx == 0 && is_vowel {
                code.push('A');
            } else if !is_vowel && low != 'h' && low != 'w' {
                code.push(ch.to_ascii_uppercase());
            } else if idx == 0 && (low == 'h' || low == 'w') {
                code.push(ch.to_ascii_uppercase());
            }
        }
        if code.is_empty() {
            code.push('A');
        }
        out.push(code);
    }
    out.join(" ")
}

pub fn tight_phonetic_code(text: &str) -> String {
    let words: Vec<String> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    if words.is_empty() {
        return String::new();
    }

    let mut parts = Vec::new();
    for w in words {
        let base = phonetic_code(&w);
        let mut v = w
            .replace("ea", "I")
            .replace("ee", "I")
            .replace("ie", "I")
            .replace("ey", "I")
            .replace("ai", "E")
            .replace("ay", "E")
            .replace("ei", "E")
            .replace("oo", "U")
            .replace("ou", "U")
            .replace("ow", "U")
            .replace("ew", "U");
        if v.ends_with('y') {
            v.pop();
            v.push('I');
        }
        let v_sig = v
            .chars()
            .find(|c| matches!(c, 'I' | 'E' | 'U' | 'a' | 'e' | 'i' | 'o' | 'u'))
            .map(|c| c.to_ascii_uppercase());
        match v_sig {
            Some(vs) => parts.push(format!("{base}:{vs}")),
            None => parts.push(base),
        }
    }
    parts.join(" ")
}

pub struct WordPredictor {
    pub base_freq: HashMap<String, u32>,
    pub valid_words: HashSet<String>,
}

impl WordPredictor {
    pub fn new() -> Self {
        let base_freq = build_base_frequency_table();
        let valid_words: HashSet<String> = base_freq.keys().cloned().collect();
        Self {
            base_freq,
            valid_words,
        }
    }

    pub fn is_known_complete_word(&self, store: &BinaryStore, word: &str, app_id: Option<&str>) -> bool {
        let lw = word
            .trim_matches(|c: char| ".,!?;:\"'()[]{}".contains(c))
            .to_lowercase();
        if lw.is_empty() {
            return true;
        }
        if self.valid_words.contains(&lw) {
            return true;
        }
        let vocab = store.get_user_vocab_counts(app_id);
        if vocab.keys().any(|k| k.to_lowercase() == lw) {
            return true;
        }
        let corrs = store.get_corrections(app_id);
        corrs.iter().any(|c| c.target_text.to_lowercase() == lw)
    }

    pub fn predict_completion(
        &self,
        store: &BinaryStore,
        prefix: &str,
        prev_word: &str,
        app_id: Option<&str>,
        min_prefix_len: usize,
    ) -> Option<String> {
        let clean_prefix: String = prefix
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '\'' || *c == '-')
            .collect();
        if clean_prefix.len() < min_prefix_len {
            return None;
        }
        let lp = clean_prefix.to_lowercase();
        if self.is_known_complete_word(store, &lp, app_id) {
            return None;
        }

        let mut scores: HashMap<String, f32> = HashMap::new();
        for c in store.get_corrections(app_id) {
            if !c.target_text.contains(' ')
                && c.target_text.to_lowercase().starts_with(&lp)
                && c.target_text.len() > lp.len()
            {
                *scores.entry(c.target_text).or_insert(0.0) += 5000.0 + (c.learn_count as f32) * 400.0;
            }
        }
        if !prev_word.is_empty() {
            for (cand, cnt) in store.get_bigram_candidates(prev_word, app_id).into_iter().take(40) {
                if cand.to_lowercase().starts_with(&lp) && cand.len() > lp.len() {
                    *scores.entry(cand).or_insert(0.0) += 1200.0 + (cnt as f32) * 150.0;
                }
            }
        }
        for (word, cnt) in store.get_user_vocab_counts(app_id) {
            if word.to_lowercase().starts_with(&lp) && word.len() > lp.len() {
                *scores.entry(word).or_insert(0.0) += 250.0 + (cnt as f32) * 40.0;
            }
        }
        for (word, rank) in &self.base_freq {
            if word.starts_with(&lp) && word.len() > lp.len() {
                *scores.entry(word.clone()).or_insert(0.0) += *rank as f32;
            }
        }

        let (mut best, score) = scores
            .into_iter()
            .max_by(|a, b| a.1.total_cmp(&b.1))?;
        if score < 20.0 {
            return None;
        }
        if clean_prefix.chars().next().is_some_and(|c| c.is_uppercase())
            && best.chars().all(|c| c.is_lowercase())
        {
            let mut cs = best.chars();
            if let Some(first) = cs.next() {
                best = format!("{}{}", first.to_uppercase(), cs.as_str());
            }
        }
        Some(best)
    }

    pub fn complete_trailing_stem(
        &self,
        store: &BinaryStore,
        text: &str,
        app_id: Option<&str>,
    ) -> (String, Option<(String, String)>) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return (text.to_string(), None);
        }
        let mut stem_end = trimmed.len();
        let mut punct = "";
        if let Some(last) = trimmed.chars().last() {
            if matches!(last, '.' | '!' | '?') {
                punct = &trimmed[trimmed.len() - last.len_utf8()..];
                stem_end -= last.len_utf8();
            }
        }
        let without_punct = &trimmed[..stem_end];
        let stem_start = without_punct
            .rfind(|c: char| !c.is_ascii_alphabetic())
            .map(|i| i + 1)
            .unwrap_or(0);
        let stem = &without_punct[stem_start..];
        if stem.len() < 4 || !stem.chars().all(|c| c.is_ascii_alphabetic()) {
            return (text.to_string(), None);
        }
        if self.is_known_complete_word(store, stem, app_id) {
            return (text.to_string(), None);
        }
        let before = &without_punct[..stem_start];
        let prev_word = before
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'' && c != '-')
            .filter(|t| !t.is_empty())
            .last()
            .unwrap_or("");
        if let Some(pred) = self.predict_completion(store, stem, prev_word, app_id, 4) {
            return (format!("{before}{pred}{punct}"), Some((stem.to_string(), pred)));
        }
        (text.to_string(), None)
    }
}
