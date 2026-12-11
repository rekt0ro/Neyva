use unicode_normalization::UnicodeNormalization;

fn is_diacritic_mark(character: char) -> bool {
    matches!(
        character as u32,
        0x0300..=0x036f
            | 0x0483..=0x0489
            | 0x1ab0..=0x1aff
            | 0x1dc0..=0x1dff
            | 0x20d0..=0x20ff
            | 0xfe20..=0xfe2f
    )
}

pub(crate) fn fold_artist_diacritics(value: &str) -> String {
    let mut folded = String::with_capacity(value.len());
    for character in value.nfkd().flat_map(char::to_lowercase) {
        match character {
            'æ' => folded.push_str("ae"),
            'œ' => folded.push_str("oe"),
            'ß' => folded.push_str("ss"),
            'ð' | 'đ' => folded.push('d'),
            'ħ' => folded.push('h'),
            'ı' => folded.push('i'),
            'ł' => folded.push('l'),
            'ŋ' => folded.push('n'),
            'ø' => folded.push('o'),
            'þ' => folded.push_str("th"),
            'ŧ' => folded.push('t'),
            'ƒ' => folded.push('f'),
            'ƀ' => folded.push('b'),
            'ƚ' => folded.push('l'),
            'ĸ' => folded.push('k'),
            character if is_diacritic_mark(character) => {}
            character => folded.push(character),
        }
    }
    folded
}

#[cfg(test)]
mod tests {
    use super::fold_artist_diacritics;

    #[test]
    fn folds_composed_decomposed_and_non_decomposing_latin_variants() {
        for (plain, decorated) in [
            ("Lukasz", "Łukasz"),
            ("Beyonce", "Beyoncé"),
            ("Bjork", "Björk"),
            ("Motley Crue", "Mötley Crüe"),
            ("Sigur Ros", "Sigur Rós"),
            ("Soren", "Søren"),
            ("Aether", "Æther"),
            ("Oeuvre", "Œuvre"),
            ("Strasse", "Straße"),
            ("Dvorak", "Dvořák"),
            ("Thorn", "Þorn"),
        ] {
            assert_eq!(
                fold_artist_diacritics(plain),
                fold_artist_diacritics(decorated),
                "{plain} / {decorated}"
            );
        }
    }

    #[test]
    fn folds_composed_and_decomposed_sequences_identically() {
        assert_eq!(
            fold_artist_diacritics("Cafe\u{301}"),
            fold_artist_diacritics("Café")
        );
        assert_eq!(
            fold_artist_diacritics("Jose\u{301}"),
            fold_artist_diacritics("José")
        );
    }

    #[test]
    fn preserves_non_latin_letters_and_script_specific_marks() {
        assert_eq!(fold_artist_diacritics("Москва"), "москва");
        assert_eq!(fold_artist_diacritics("東京"), "東京");
        assert_eq!(fold_artist_diacritics("Ελλάδα"), "ελλαδα");
        assert_eq!(fold_artist_diacritics("किरण"), "किरण");
    }
}
