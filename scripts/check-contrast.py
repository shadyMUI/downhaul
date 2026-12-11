"""Check the contrast ratios of the Downhaul palette.

WCAG 2.1: 4.5:1 is the minimum for normal text, 3:1 for large text and for
interface borders that carry meaning. 7:1 is the AAA level.

Usage: python scripts/check-contrast.py
"""

PAIRS = [
    # (label, foreground, background, minimum)
    ("light / text on page", "#0b0c0e", "#f2f3f5", 4.5),
    ("light / text on card", "#0b0c0e", "#ffffff", 4.5),
    ("light / secondary on card", "#5a6169", "#ffffff", 4.5),
    ("light / secondary on page", "#5a6169", "#f2f3f5", 4.5),
    ("light / tertiary on page", "#626a73", "#f2f3f5", 4.5),
    ("light / accent text on card", "#0b6e5b", "#ffffff", 4.5),
    ("light / white on accent", "#ffffff", "#0b6e5b", 4.5),
    ("light / danger on card", "#b3261e", "#ffffff", 4.5),
    ("light / warn on card", "#8a5a00", "#ffffff", 4.5),
    ("dark / text on page", "#f5f7f8", "#0a0b0d", 4.5),
    ("dark / text on card", "#f5f7f8", "#131619", 4.5),
    ("dark / secondary on card", "#a7afb8", "#131619", 4.5),
    ("dark / secondary on page", "#a7afb8", "#0a0b0d", 4.5),
    ("dark / tertiary on page", "#8b949d", "#0a0b0d", 4.5),
    ("dark / accent text on card", "#46e0b4", "#131619", 4.5),
    ("dark / ink on accent", "#04211a", "#46e0b4", 4.5),
    ("dark / danger on card", "#ff8a7a", "#131619", 4.5),
    ("dark / warn on card", "#ffc46b", "#131619", 4.5),
    ("light / card edge on page", "#e3e6ea", "#f2f3f5", 1.0),
    ("dark / card edge on page", "#252a2f", "#0a0b0d", 1.0),
]


def channel(value: int) -> float:
    amount = value / 255
    return amount / 12.92 if amount <= 0.04045 else ((amount + 0.055) / 1.055) ** 2.4


def luminance(color: str) -> float:
    color = color.lstrip("#")
    red, green, blue = (int(color[index : index + 2], 16) for index in (0, 2, 4))
    return 0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue)


def ratio(foreground: str, background: str) -> float:
    first = luminance(foreground)
    second = luminance(background)
    lighter, darker = max(first, second), min(first, second)
    return (lighter + 0.05) / (darker + 0.05)


def main() -> int:
    failed = 0
    print(f"{'pair':34} {'ratio':>7}  {'min':>4}  level")
    for label, foreground, background, minimum in PAIRS:
        value = ratio(foreground, background)
        if minimum < 3:
            level = "decorative"
        else:
            level = "AAA" if value >= 7 else "AA" if value >= 4.5 else "large only" if value >= 3 else "fail"
        ok = value >= minimum
        if not ok:
            failed += 1
        print(f"{label:34} {value:6.2f}:1  {minimum:4.1f}  {level}{'' if ok else '  <-- below minimum'}")
    print()
    print("all pairs pass" if failed == 0 else f"{failed} pair(s) below the minimum")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
