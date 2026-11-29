#[cfg(test)]
use super::*;
use super::highlight::exact_name_query;
use super::price_history::js_math_round;
use crate::stats::parse_sqlite_utc;

    #[test]
    fn day_hash_matches_node() {
        // Generated with node from stats.js dayHash (V8 Math.imul).
        assert_eq!(day_hash("cotd:2026-11-12"), 2060033578);
        assert_eq!(day_hash("show:2026-11-12"), 2741042831);
        assert_eq!(day_hash("cotd:2026-03-08"), 828028856);
        assert_eq!(day_hash(""), 2166136261);
    }

    #[test]
    fn safe_gate() {
        assert!(safe_free_text("black creature"));
        assert!(safe_free_text("Lightning Bolt"));
        assert!(safe_free_text("a1 b2"));
        assert!(!safe_free_text("is:land"));
        assert!(!safe_free_text("bolt or lightning"));
        assert!(!safe_free_text("BOLT AND lightning"));
        assert!(!safe_free_text("!\"Lightning Bolt\""));
        assert!(!safe_free_text("a)b"));
        assert!(!safe_free_text("a-b"));
        assert!(!safe_free_text("a.b"));
        assert!(!safe_free_text(""));
        assert!(!safe_free_text("   "));
    }

    #[test]
    fn slug_matches_node_cases() {
        // Generated with node from stats.js edhrecSlug.
        assert_eq!(edhrec_slug("Lightning Bolt"), "lightning-bolt");
        assert_eq!(edhrec_slug("K'rrik, Son of Andan"), "krrik-son-of-andan");
        assert_eq!(edhrec_slug("Èterka, Weathered Explorer"), "eterka-weathered-explorer");
        assert_eq!(edhrec_slug("A // B"), "a");
        assert_eq!(edhrec_slug(""), "");
        assert_eq!(edhrec_slug("---"), "");
        assert_eq!(edhrec_slug("Giseïla, the Broken Blade"), "giseila-the-broken-blade");
        assert_eq!(edhrec_slug("Æthersprens"), "thersprens");
        assert_eq!(edhrec_slug("  Trim  Me  "), "trim-me");
        assert_eq!(edhrec_slug("Ür, Fëanor’s"), "ur-feanors");
    }

    #[test]
    fn slug_matches_node_full_corpus() {
        // Node-pinned corpus: every non-ASCII card name in the e2e DB copy
        // plus adversarial shapes (stroke letters with NO canonical
        // decomposition — ı Đđ Ħħ Łł Ŋŋ Ŧŧ — which Node drops to a
        // separator; generated with node against
        // backend/src/utils/edhrecSynergy.js commanderSlug). The earlier
        // 10-case vector let cards_meta's NFD table ship fake decompositions
        // for the stroke letters (U+0131 → "i" etc.); these pin the fix.
        let vectors: &[(&str, &str)] = &[
            ("Adéwalé, Breaker of Chains", "adewale-breaker-of-chains"),
            ("Adéwalé, Breaker of Chains // Adéwalé, Breaker of Chains", "adewale-breaker-of-chains"),
            ("Altaïr Ibn-La'Ahad", "altair-ibn-laahad"),
            ("Andúril, Flame of the West", "anduril-flame-of-the-west"),
            ("Andúril, Narsil Reforged", "anduril-narsil-reforged"),
            ("Araña, Heart of the Spider", "arana-heart-of-the-spider"),
            ("Arna Kennerüd, Skycaptain", "arna-kennerud-skycaptain"),
            ("Arwen Undómiel", "arwen-undomiel"),
            ("Aveline de Grandpré", "aveline-de-grandpre"),
            ("Barad-dûr", "barad-dur"),
            ("Bartolomé del Presidio", "bartolome-del-presidio"),
            ("Bespoke Bō", "bespoke-bo"),
            ("Bösium Strip", "bosium-strip"),
            ("Chicken à la King", "chicken-a-la-king"),
            ("Clavileño, First of the Blessed", "clavileno-first-of-the-blessed"),
            ("Círdan the Shipwright", "cirdan-the-shipwright"),
            ("Dandân", "dandan"),
            ("Dáin Ironfoot", "dain-ironfoot"),
            ("Dáin of the Ancient Halls", "dain-of-the-ancient-halls"),
            ("Dáin's Company", "dains-company"),
            ("Dáin, Lord of the Iron Hills", "dain-lord-of-the-iron-hills"),
            ("Déjà Vu", "deja-vu"),
            ("Dúnedain Blade", "dunedain-blade"),
            ("Dúnedain Rangers", "dunedain-rangers"),
            ("El-Hajjâj", "el-hajjaj"),
            ("Everett K. Ross, Hapless Attaché", "everett-k-ross-hapless-attache"),
            ("Fíli and Kíli, Joyous", "fili-and-kili-joyous"),
            ("Fíli the Pathfinder", "fili-the-pathfinder"),
            ("Galadriel of Lothlórien", "galadriel-of-lothlorien"),
            ("Gilraen, Dúnedain Protector", "gilraen-dunedain-protector"),
            ("Glóin the Mighty // Easy Pickings", "gloin-the-mighty"),
            ("Glóin, Dwarf Emissary", "gloin-dwarf-emissary"),
            ("Grishnákh, Brash Instigator", "grishnakh-brash-instigator"),
            ("Gríma, Saruman's Footman", "grima-sarumans-footman"),
            ("Hamato Ninpō", "hamato-ninpo"),
            ("Ifh-Bíff Efreet", "ifh-biff-efreet"),
            ("Khârn the Betrayer", "kharn-the-betrayer"),
            ("Kíli the Resourceful", "kili-the-resourceful"),
            ("Lim-Dûl the Necromancer", "lim-dul-the-necromancer"),
            ("Lim-Dûl's Hex", "lim-duls-hex"),
            ("Lim-Dûl's Paladin", "lim-duls-paladin"),
            ("Lim-Dûl's Vault", "lim-duls-vault"),
            ("Lord of the Nazgûl", "lord-of-the-nazgul"),
            ("Lothlórien Blade", "lothlorien-blade"),
            ("Lórien Revealed", "lorien-revealed"),
            ("Mauhúr, Uruk-hai Captain", "mauhur-uruk-hai-captain"),
            ("Mists of Lórien", "mists-of-lorien"),
            ("Mjölnir's Might", "mjolnirs-might"),
            ("Mjölnir, Hammer of Thor", "mjolnir-hammer-of-thor"),
            ("Nazgûl", "nazgul"),
            ("Nazgûl Battle-Mace", "nazgul-battle-mace"),
            ("Oath of Lim-Dûl", "oath-of-lim-dul"),
            ("Olórin's Searing Light", "olorins-searing-light"),
            ("Palantír of Orthanc", "palantir-of-orthanc"),
            ("Rasaad, Monk of Selûne", "rasaad-monk-of-selune"),
            ("Ratonhnhaké꞉ton", "ratonhnhaketon"),
            ("Robo-Piñata", "robo-pinata"),
            ("Sauté", "saute"),
            ("Sméagol, Helpful Guide", "smeagol-helpful-guide"),
            ("Song of Eärendil", "song-of-earendil"),
            ("Soothing of Sméagol", "soothing-of-smeagol"),
            ("Surtr, Fiery Jötun", "surtr-fiery-jotun"),
            ("Séance Board", "seance-board"),
            ("The Balrog, Flame of Udûn", "the-balrog-flame-of-udun"),
            ("The Ultimate Nightmare of Wizards of the Coast® Customer Service", "the-ultimate-nightmare-of-wizards-of-the-coast-customer-service"),
            ("Thrór's Map", "thrors-map"),
            ("Théoden, King of Rohan", "theoden-king-of-rohan"),
            ("Troll of Khazad-dûm", "troll-of-khazad-dum"),
            ("Uglúk of the White Hand", "ugluk-of-the-white-hand"),
            ("Võx, Child of the Collective", "vox-child-of-the-collective"),
            ("Éomer of the Riddermark", "eomer-of-the-riddermark"),
            ("Éomer, King of Rohan", "eomer-king-of-rohan"),
            ("Éomer, Marshal of Rohan", "eomer-marshal-of-rohan"),
            ("Éowyn, Fearless Knight", "eowyn-fearless-knight"),
            ("Éowyn, Lady of Rohan", "eowyn-lady-of-rohan"),
            ("Éowyn, Shieldmaiden", "eowyn-shieldmaiden"),
            ("Óin the Brave", "oin-the-brave"),
            ("Tıbir Tamı", "t-bir-tam"),
            ("Đavid", "avid"),
            ("đ", ""),
            ("Ħama", "ama"),
            ("ħ", ""),
            ("Łegend", "egend"),
            ("ł", ""),
            ("Ŋakira", "akira"),
            ("ŋ", ""),
            ("Ŧor", "or"),
            ("ŧ", ""),
            ("İstanbul", "istanbul"),
            ("Æthersprens", "thersprens"),
            ("ß", ""),
            ("Giseïla, the Broken Blade", "giseila-the-broken-blade"),
            ("Ür, Fëanor’s", "ur-feanors"),
            ("Mox ± Diamond", "mox-diamond"),
            ("Serra Ângel ™", "serra-angel"),
            ("A // B", "a"),
            ("  Trim  Me  ", "trim-me"),
            ("---", ""),
            ("", ""),
            ("K’rrík, Son of Àndàn", "krrik-son-of-andan"),
            ("Zoë, Player One", "zoe-player-one"),
            ("Llanowar Auger", "llanowar-auger"),
            ("Crucible of Worlds", "crucible-of-worlds"),
            ("Ωmega", "mega"),
            ("Ω", ""),
            ("Naïve", "naive"),
            ("Bosh, Iron Golem", "bosh-iron-golem"),
            ("Léon", "leon"),
            ("ÁB", "ab"),
            ("a̧", "a"),
            ("M’uıdart", "mu-dart"),
            ("War™", "war"),
            ("C.A.M.P.", "c-a-m-p"), // dots/commas are separators — only ['’] is dropped outright
            ("R.A.X.O.S.", "r-a-x-o-s"),
        ];
        for (name, want) in vectors {
            assert_eq!(&edhrec_slug(name), want, "edhrec_slug({name:?})");
        }
    }

    /// Full-DB differential harness (lane-B iter-11): SCRYBOX_SLUG_CORPUS
    /// points at a TSV of `name\texpected` generated with node from
    /// backend/src/utils/edhrecSynergy.js commanderSlug over EVERY distinct
    /// card_cache.name in a DB copy. Skipped unless the env var is set, so
    /// the committed suite stays hermetic; run:
    ///   node -e '…dump TSV…' && SCRYBOX_SLUG_CORPUS=/path cargo test --lib slug_matches_node_db_corpus_full
    #[test]
    fn slug_matches_node_db_corpus_full() {
        let Ok(path) = std::env::var("SCRYBOX_SLUG_CORPUS") else {
            eprintln!("SCRYBOX_SLUG_CORPUS unset — skipping full-DB slug diff");
            return;
        };
        let corpus = std::fs::read_to_string(&path).expect("corpus file");
        let mut n = 0;
        for line in corpus.lines() {
            let (name, want) = line.split_once('\t').expect("TSV line");
            assert_eq!(&edhrec_slug(name), want, "edhrec_slug({name:?})");
            n += 1;
        }
        assert!(n > 1000, "corpus too small ({n}) — wrong file?");
    }

    #[test]
    fn eastern_day_boundaries() {
        // Expected values from node Intl.DateTimeFormat('en-CA', tz NY).
        let ms = |s: &str| parse_sqlite_utc(&s.replace(" ", "T")).unwrap() as i64; // the Z-suffixed leg of parseSqliteUtc is strict ISO
        assert_eq!(eastern_day(ms("2026-03-08 06:59:00Z")), "2026-03-08");
        assert_eq!(eastern_day(ms("2026-03-08 07:00:00Z")), "2026-03-08");
        assert_eq!(eastern_day(ms("2026-11-01 05:59:00Z")), "2026-11-01");
        assert_eq!(eastern_day(ms("2026-11-01 06:00:00Z")), "2026-11-01");
        assert_eq!(eastern_day(ms("2026-11-10 00:00:00Z")), "2026-11-09");
        assert_eq!(eastern_day(ms("2026-01-01 04:59:00Z")), "2025-12-31");
        assert_eq!(eastern_day(ms("2026-01-01 05:00:00Z")), "2026-01-01");
    }

    #[test]
    fn math_round_is_half_up() {
        assert_eq!(js_math_round(0.5), 1.0);
        assert_eq!(js_math_round(0.4999), 0.0);
        assert_eq!(js_math_round(-0.5), -0.0);
        assert_eq!(js_math_round(2.5), 3.0);
    }

    #[test]
    fn exact_query_escapes_backslash_then_quote() {
        assert_eq!(exact_name_query("Gisela \"the\" Blade"), "!\"Gisela \\\"the\\\" Blade\"");
        assert_eq!(exact_name_query("a\\b"), "!\"a\\\\b\"");
    }

    #[test]
    fn qs_or_semantics() {
        assert_eq!(qs_or(Some("x=1"), "range", "30d"), "30d");
        assert_eq!(qs_or(Some("range="), "range", "30d"), "30d");
        assert_eq!(qs_or(Some("range=30d"), "range", "30d"), "30d");
        assert_eq!(qs_or(Some("range=a&range=b"), "range", "30d"), "a,b");
        assert_eq!(qs_or(Some("range[]=x"), "range", "30d"), "x");
        assert_eq!(qs_or(Some("range[a]=1"), "range", "30d"), "[object object]");
    }
