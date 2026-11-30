"""Draw one formula image. The TeX and the label are data, never code.

The caption is red so it reads as a reference, not as part of the formula.
"""

import json
import sys

import matplotlib

matplotlib.use("Agg")
matplotlib.rcParams["mathtext.fontset"] = "dejavusans"
import matplotlib.pyplot as plt

LABEL_COLOR = "#b00020"


def renderer_note(error):
    text = str(error)
    marker = "Unknown symbol:"
    if marker in text:
        token = text.split(marker, 1)[1].strip().split(",")[0].split()
        if token:
            return f"Unknown symbol: {token[0]}"[:180]
    expected = text.find("Expected")
    if expected >= 0:
        return text[expected:].split(" (at")[0].strip()[:180]
    return "Could not draw the formula."


def main():
    spec = json.load(sys.stdin)
    lines = spec.get("lines")
    label = spec.get("label")
    if not isinstance(lines, list) or not lines or not isinstance(label, str) or not label:
        return 1
    drawn = [" ".join(line.split()) for line in lines if isinstance(line, str)]
    if len(drawn) != len(lines) or any(not line for line in drawn):
        return 1
    count = len(drawn)
    figure = plt.figure(figsize=(8, 0.7 * count + 0.9), dpi=140)
    figure.patch.set_facecolor("white")
    for index, line in enumerate(drawn):
        y = 1 - (index + 0.7) / (count + 1.4)
        figure.text(0.5, y, f"${line}$", ha="center", va="center", fontsize=18)
    figure.text(
        0.5,
        0.08,
        label,
        ha="center",
        va="center",
        fontsize=12,
        fontfamily="DejaVu Sans",
        color=LABEL_COLOR,
    )
    figure.savefig(
        sys.stdout.buffer,
        format="png",
        facecolor="white",
        bbox_inches="tight",
        pad_inches=0.28,
    )
    plt.close(figure)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        sys.stderr.write(renderer_note(error) + "\n")
        sys.exit(1)
