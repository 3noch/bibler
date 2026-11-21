//! Corrections to the NET's eBible export (`data/source/engnet`), applied as it is read: the vendored files stay
//! verbatim (see `Fix`).
//!
//! **Dropped place names** (found 2026-11-21, from a report of Matthew 2:1): in 32 verses the export lost text at a
//! place name, from a single name (`the region of Tyre` for "Tyre and Sidon", Matthew 15:21) to the rest of the verse
//! (Matthew 2:1 stops at "Bethlehem"); eBible's own HTML edition has the same gaps. The NET links place names to its
//! maps, and the lost text is always at such a name, so the conversion most likely dropped map-linked spans. They were
//! found by comparing every verse with the NET's API (labs.bible.org, an older edition) and confirmed against the
//! NET's second edition on Bible Gateway, whose words restore them here. Differences that are revisions between
//! editions (rewordings, moved verse boundaries, no place name at the gap) were left alone.

use crate::Fix;

const DROPPED: &str = "the export dropped text at a map-linked place name; restored from the NET's second edition";

/// Every correction, in book order.
pub const NET_FIXES: &[Fix] = &[
    // JOS 7:2
    Fix {
        file: "07-JOS",
        from: r#"927"\w* \w Jericho|strong="H3405"\w*"#,
        to: r#"927"\w* \w Jericho|strong="H3405"\w* to Ai (which is located near Beth Aven, east of Bethel"#,
        why: DROPPED,
    },
    // JOS 10:1
    Fix {
        file: "07-JOS",
        from: r#"ng|strong="H4428"\w* \w of|strong="H4428"\w* \w Jerusalem|strong="H3389"\w*,"#,
        to: r#"ng|strong="H4428"\w* \w of|strong="H4428"\w* \w Jerusalem|strong="H3389"\w*, heard how Joshua captured Ai and annihilated it and its king as he did Jericho"#,
        why: DROPPED,
    },
    // JOS 16:1
    Fix {
        file: "07-JOS",
        from: r#"\w at|strong="H3383"\w* \w Jericho|strong="H3405"\w*"#,
        to: r#"\w at|strong="H3383"\w* \w Jericho|strong="H3405"\w* to the waters of Jericho to the east, through the desert and on up from Jericho into the hill country of Bethel."#,
        why: DROPPED,
    },
    // 1KI 9:15
    Fix {
        file: "12-1KI",
        from: r#""H3389"\w*, \w and|strong="H3068"\w*"#,
        to: r#""H3389"\w*, \w and|strong="H3068"\w* the cities of Hazor, Megiddo, and"#,
        why: DROPPED,
    },
    // EZR 3:7
    Fix { file: "16-EZR", from: r#"28"\w* Sidon"#, to: r#"28"\w* Sidon and Tyre,"#, why: DROPPED },
    Fix {
        file: "22-ECC",
        from: "\\w Pleasure|strong=\"H8057\"\\w* \\w I|",
        to: "\\w Pleasure|strong=\"H8057\"\\w*\n\\p \\w I|",
        why: "the heading before Ecclesiastes 2:1 runs on into the verse (`\\s1 Futility of Self-Indulgent Pleasure I \
              thought to myself,`): the verse's first words, which the NET prints after the heading",
    },
    // JER 24:1
    Fix {
        file: "25-JER",
        from: r#"8269"\w* \w of|strong="H1121"\w* \w Judah|strong="H3063"\w*,"#,
        to: r#"8269"\w* \w of|strong="H1121"\w* \w Judah|strong="H3063"\w* from Jerusalem,"#,
        why: DROPPED,
    },
    // JER 25:22
    Fix {
        file: "25-JER",
        from: r#"65"\w*, \w all|strong="H3605"\w* \w the|strong="H3605"\w* \w kings|strong="H4428"\w* \w of|strong="H4428"\w*"#,
        to: r#"65"\w*, \w all|strong="H3605"\w* \w the|strong="H3605"\w* \w kings|strong="H4428"\w* \w of|strong="H4428"\w* Sidon; all the kings of"#,
        why: DROPPED,
    },
    // JER 27:3
    Fix {
        file: "25-JER",
        from: r#", \w Tyre|strong="H6865"\w*,"#,
        to: r#", \w Tyre|strong="H6865"\w*, and Sidon. Send them through the envoys who have come to Jerusalem"#,
        why: DROPPED,
    },
    // JER 41:5
    Fix {
        file: "25-JER",
        from: r#"68"\w* \w Samaria|strong="H8111"\w*."#,
        to: r#"68"\w* \w Samaria|strong="H8111"\w*. They had shaved off their beards, torn their clothes, and cut themselves to show they were mourning. They were carrying grain offerings and incense to present at the temple of the Lord in Jerusalem."#,
        why: DROPPED,
    },
    // JER 47:4
    Fix {
        file: "25-JER",
        from: r#""H3588"\w* \w Tyre|strong="H6865"\w*"#,
        to: r#""H3588"\w* \w Tyre|strong="H6865"\w* and Sidon."#,
        why: DROPPED,
    },
    // MAT 2:1
    Fix {
        file: "70-MAT",
        from: r#""G1080"\w* \w in|strong="G1722"\w* Bethlehem"#,
        to: r#""G1080"\w* \w in|strong="G1722"\w* Bethlehem in Judea, in the time of King Herod, wise men from the East came to Jerusalem"#,
        why: DROPPED,
    },
    // MAT 4:13
    Fix {
        file: "70-MAT",
        from: r#"ong="G2064"\w* \w Nazareth|strong="G3478"\w*"#,
        to: r#"ong="G2064"\w* \w Nazareth|strong="G3478"\w* to make his home in Capernaum"#,
        why: DROPPED,
    },
    // MAT 11:21
    Fix {
        file: "70-MAT",
        from: r#"w* \w in|strong="G1722"\w* \w Tyre|strong="G5184"\w*"#,
        to: r#"w* \w in|strong="G1722"\w* \w Tyre|strong="G5184"\w* and Sidon,"#,
        why: DROPPED,
    },
    // MAT 15:21
    Fix {
        file: "70-MAT",
        from: r#""G2532"\w* \w Tyre|strong="G5184"\w*"#,
        to: r#""G2532"\w* \w Tyre|strong="G5184"\w* and Sidon."#,
        why: DROPPED,
    },
    // MRK 3:8
    Fix {
        file: "71-MRK",
        from: r#"v 8  \w Jerusalem|strong="G2414"\w*,"#,
        to: r#"v 8  \w Jerusalem|strong="G2414"\w*, Idumea, beyond the Jordan River, and around Tyre and Sidon"#,
        why: DROPPED,
    },
    // MRK 7:31
    Fix {
        file: "71-MRK",
        from: r#""G1537"\w* \w Tyre|strong="G5184"\w*"#,
        to: r#""G1537"\w* \w Tyre|strong="G5184"\w* and came through Sidon"#,
        why: DROPPED,
    },
    // LUK 2:4
    Fix {
        file: "72-LUK",
        from: r#"37"\w* \w Nazareth|strong="G3478"\w*"#,
        to: r#"37"\w* \w Nazareth|strong="G3478"\w* in Galilee to Judea, to the city of David called Bethlehem,"#,
        why: DROPPED,
    },
    // LUK 6:17
    Fix {
        file: "72-LUK",
        from: r#"g="G2064"\w* \w Jerusalem|strong="G2419"\w*,"#,
        to: r#"g="G2064"\w* \w Jerusalem|strong="G2419"\w*, and from the seacoast of Tyre and Sidon."#,
        why: DROPPED,
    },
    // LUK 10:13
    Fix {
        file: "72-LUK",
        from: r#"w* \w in|strong="G1722"\w* \w Tyre|strong="G5184"\w*"#,
        to: r#"w* \w in|strong="G1722"\w* \w Tyre|strong="G5184"\w* and Sidon,"#,
        why: DROPPED,
    },
    // LUK 10:30
    Fix {
        file: "72-LUK",
        from: r#"ng="G2597"\w* \w Jerusalem|strong="G2419"\w*"#,
        to: r#"ng="G2597"\w* \w Jerusalem|strong="G2419"\w* to Jericho,"#,
        why: DROPPED,
    },
    // JHN 4:46
    Fix {
        file: "73-JHN",
        from: r#""G1519"\w* \w Cana|strong="G2580"\w*"#,
        to: r#""G1519"\w* \w Cana|strong="G2580"\w* in Galilee where he had made the water wine. In Capernaum"#,
        why: DROPPED,
    },
    // ACT 11:27
    Fix {
        file: "74-ACT",
        from: r#"8"\w* \w Jerusalem|strong="G2414"\w*"#,
        to: r#"8"\w* \w Jerusalem|strong="G2414"\w* to Antioch."#,
        why: DROPPED,
    },
    // ACT 12:20
    Fix { file: "74-ACT", from: r#"g="G5183"\w*"#, to: r#"g="G5183"\w* and Sidon."#, why: DROPPED },
    // ACT 14:6
    Fix {
        file: "74-ACT",
        from: r#"532"\w* \w Lystra|strong="G3082"\w* \w and|strong="G2532"\w*"#,
        to: r#"532"\w* \w Lystra|strong="G3082"\w* \w and|strong="G2532"\w* Derbe and"#,
        why: DROPPED,
    },
    // ACT 14:21
    Fix { file: "74-ACT", from: r#"="G3082"\w*,"#, to: r#"="G3082"\w*, to Iconium, and to Antioch."#, why: DROPPED },
    // ACT 16:1
    Fix {
        file: "74-ACT",
        from: r#"* \w to|strong="G1519"\w* \w Derbe|strong="G1191"\w*"#,
        to: r#"* \w to|strong="G1519"\w* \w Derbe|strong="G1191"\w* and to Lystra."#,
        why: DROPPED,
    },
    // ACT 18:1
    Fix { file: "74-ACT", from: r#"7"\w* Athens"#, to: r#"7"\w* Athens and went to Corinth."#, why: DROPPED },
    // ACT 18:22
    Fix {
        file: "74-ACT",
        from: r#" at|strong="G1519"\w* \w Caesarea|strong="G2542"\w*,"#,
        to: r#" at|strong="G1519"\w* \w Caesarea|strong="G2542"\w*, he went up and greeted the church at Jerusalem and then went down to Antioch."#,
        why: DROPPED,
    },
    // ACT 19:1
    Fix {
        file: "74-ACT",
        from: r#"="G2882"\w*,"#,
        to: r#"="G2882"\w*, Paul went through the inland regions and came to Ephesus."#,
        why: DROPPED,
    },
    // ACT 20:4
    Fix {
        file: "74-ACT",
        from: r#"ng="G2532"\w* Berea,"#,
        to: r#"ng="G2532"\w* Berea, Aristarchus and Secundus from Thessalonica, Gaius from Derbe,"#,
        why: DROPPED,
    },
    // ACT 20:16
    Fix {
        file: "74-ACT",
        from: r#"096"\w* \w Ephesus|strong="G2181"\w*"#,
        to: r#"096"\w* \w Ephesus|strong="G2181"\w* so as not to spend time in the province of Asia, for he was hurrying to arrive in Jerusalem,"#,
        why: DROPPED,
    },
    // 2TI 3:11
    Fix { file: "85-2TI", from: r"\w* Antioch,", to: r"\w* Antioch, in Iconium, and in Lystra.", why: DROPPED },
];
