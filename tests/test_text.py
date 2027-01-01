import random
import sys
import unittest
from typing import Any, cast

from torva_db._rust import Pattern, one_case, prefix_end, words

WORDS = (
    ("", []),
    ("  ... !? ", []),
    ("The quick, brown fox.", ["the", "quick", "brown", "fox"]),
    ("the THE The", ["the", "the", "the"]),
    ("don't stop", ["don", "t", "stop"]),
    ("snake_case kebab-case", ["snake", "case", "kebab", "case"]),
    ("3.14 abc123", ["3", "14", "abc123"]),
    ("Stra\u00dfe STRASSE", ["strasse", "strasse"]),
    (
        "\u03a3\u03af\u03c3\u03c5\u03c6\u03bf\u03c2",
        ["\u03c3\u03af\u03c3\u03c5\u03c6\u03bf\u03c3"],
    ),
    ("caf\u00e9 cafe\u0301 cafe", ["caf\u00e9", "caf\u00e9", "cafe"]),
    ("\ufb01ne \uff21\uff22", ["fine", "ab"]),
    ("co\u00adoperate a\u200bb", ["cooperate", "a", "b"]),
    ("I \u2764\ufe0f tea", ["i", "tea"]),
    ("\u0301x", ["x"]),
    ("\u0390 \u03b9\u0308\u0301", ["\u0390", "\u0390"]),
    ("\u0928\u092e\u0938\u094d\u0924\u0947", ["\u0928\u092e\u0938\u094d\u0924\u0947"]),
    ("\u6771\u4eac\u90fd", ["\u6771\u4eac\u90fd"]),
)


def like(value, pattern):
    if not pattern:
        return not value
    if pattern[0] == "%":
        return any(like(value[i:], pattern[1:]) for i in range(len(value) + 1))
    if not value:
        return False
    if pattern[0] == "_":
        return like(value[1:], pattern[1:])
    if pattern[0] == "\\":
        pattern = pattern[1:]
    return value[0] == pattern[0] and like(value[1:], pattern[1:])


class WordTests(unittest.TestCase):
    def test_words(self):
        for text, expected in WORDS:
            with self.subTest(text=text):
                self.assertEqual(words(text), expected)

    def test_each_word_stands_alone(self):
        rng = random.Random(1)
        ranges = ((0x20, 0x250), (0x300, 0x370), (0x900, 0x980), (0x200B, 0x2010))
        characters = [chr(c) for low, high in ranges for c in range(low, high)]
        for _ in range(5000):
            text = "".join(rng.choices(characters, k=8))
            for word in words(text):
                self.assertEqual(words(word), [word], ascii(text))

    def test_rejects_other_types(self):
        for value in (None, b"x", 1):
            with self.assertRaises(TypeError):
                words(cast(Any, value))


class PatternTests(unittest.TestCase):
    def test_examples(self):
        for pattern, value, expected in (
            ("Ann%", "Anna", True),
            ("Ann%", "anna", False),
            ("%nn%", "Anna", True),
            ("%na", "Anna", True),
            ("%nn", "Anna", False),
            ("A_n_", "Anna", True),
            ("Anna", "Anna", True),
            ("Anna", "Anna\n", False),
            ("%", "", True),
            ("", "", True),
            ("", "x", False),
            ("a%b", "a\nb", True),
            ("a.c", "abc", False),
            ("10\\%", "10%", True),
            ("10\\%", "100", False),
            ("a\\_b", "axb", False),
            ("a\\\\b", "a\\b", True),
            ("_", "\U0001f600", True),
        ):
            with self.subTest(pattern=pattern, value=value):
                self.assertEqual(Pattern.like(pattern).matches(value), expected)

    def test_matches_a_model(self):
        rng = random.Random(2)
        outcomes = {True: 0, False: 0}
        for _ in range(20000):
            pattern = "".join(
                rng.choices(("a", "b", ".", "%", "_", "\\%", "\\_"), k=rng.randrange(7))
            )
            value = "".join(rng.choices("aab.%_\n", k=rng.randrange(8)))
            expected = like(value, pattern)
            compiled = Pattern.like(pattern)
            self.assertEqual(compiled.matches(value), expected, (pattern, value))
            if expected:
                self.assertTrue(value.startswith(compiled.prefix), (pattern, value))
            outcomes[expected] += 1
        self.assertGreater(min(outcomes.values()), 1000)

    def test_caseless_examples(self):
        for pattern, value, expected in (
            ("ann%", "ANNA", True),
            ("ANN_", "anna", True),
            ("%NN%", "Anna", True),
            ("ann", "Anna", False),
            ("a\\_B", "A_b", True),
            ("a\\_b", "AXB", False),
            ("\u00c9_", "\u00e9a", True),
            ("\u03a3", "\u03c2", True),
            ("stra_e", "STRA\u1e9eE", True),
            ("\u00df", "\u1e9e", True),
            ("\u00df", "ss", False),
            ("_", "\u0130", True),
            ("i", "\u0131", False),
            ("i%", "\u0130", False),
        ):
            with self.subTest(pattern=pattern, value=value):
                compiled = Pattern.like(pattern, caseless=True)
                self.assertEqual(compiled.matches(value), expected)
                self.assertEqual(compiled.prefix, "")

    def test_caseless_matches_a_model(self):
        rng = random.Random(3)
        outcomes = {True: 0, False: 0}
        for _ in range(20000):
            pattern = "".join(
                rng.choices(("a", "A", "\u00e9", "%", "_", "\\%"), k=rng.randrange(7))
            )
            value = "".join(rng.choices("aaA\u00e9\u00c9%", k=rng.randrange(8)))
            expected = like(value.lower(), pattern.lower())
            compiled = Pattern.like(pattern, caseless=True)
            self.assertEqual(compiled.matches(value), expected, (pattern, value))
            outcomes[expected] += 1
        self.assertGreater(min(outcomes.values()), 1000)

    def test_one_case(self):
        for i in (*range(0xD800), *range(0xE000, sys.maxunicode + 1)):
            c = chr(i)
            self.assertEqual(len(one_case(c)), 1)
            for other in (c.upper(), c.lower()):
                if len(other) == 1 and c != "\u0131":
                    self.assertEqual(one_case(other), one_case(c), ascii(c))

    def test_many_wildcards_finish(self):
        self.assertFalse(Pattern.like("%a" * 30 + "%b").matches("a" * 5000))

    def test_invalid_patterns(self):
        for pattern in ("a\\", "\ud800"):
            with self.assertRaises(ValueError):
                Pattern.like(pattern)
        with self.assertRaises(TypeError):
            Pattern.like(cast(Any, None))

    def test_prefix_end(self):
        for prefix, expected in (
            ("Ann", "Ano"),
            ("", None),
            ("\U0010ffff", None),
            ("a\U0010ffff\U0010ffff", "b"),
            ("a\ud7ff", "a\ue000"),
        ):
            with self.subTest(prefix=prefix):
                self.assertEqual(prefix_end(prefix), expected)


if __name__ == "__main__":
    unittest.main()
