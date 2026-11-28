#!/usr/bin/env python3
"""Offline reference judge for switchyard routing (SY-13) and scoring (SY-20).

Reads one single-line JSON request document on standard input and writes one
single-line JSON reply document on standard output using only the Python 3
standard library, with zero external dependencies, zero network access, and
zero credentials.

Example CLI usage with switchyard claim routing and queue scoring

    switchyard claim alpha --stack /path/to/stack \\
        --describe "Run 4 shard servers that each bind their own port" \\
        --default-profile lean \\
        --judge-command python3 \\
        --judge-arg examples/reference_judge.py
"""

import json
import re
import sys

ROUTING_LABELS = ("lean", "standard", "roomy", "other")
SCORE_LABELS = ("1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "other")

WORD_NUMERALS = {
    "a": 1,
    "an": 1,
    "single": 1,
    "one": 1,
    "two": 2,
    "pair": 2,
    "three": 3,
    "four": 4,
    "five": 5,
    "six": 6,
    "seven": 7,
    "eight": 8,
    "nine": 9,
    "ten": 10,
    "eleven": 11,
    "twelve": 12,
    "thirteen": 13,
    "fourteen": 14,
    "fifteen": 15,
    "sixteen": 16,
    "twenty": 20,
}

PROCESS_NOUN_RE = re.compile(
    r"\b(?P<count>\d+|a|an|single|one|two|pair|three|four|five|six|seven|eight|"
    r"nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|twenty)\b"
    r"(?:\s+[^\s,.;:!?()]+){0,3}?\s+"
    r"\b(?:processes|process|servers|server|services|service|workers|worker|"
    r"shards|shard|replicas|replica|tenants|tenant|daemons|daemon|"
    r"listeners|listener|instances|instance|nodes|node|apps|app|"
    r"apis|api)\b",
    re.IGNORECASE,
)


def _build_choice_reply(model, question, labels, choice, confidence):
    other_count = len(labels) - 1
    rest = round((1.0 - confidence) / other_count, 6)
    probabilities = {}
    for label in labels:
        probabilities[label] = confidence if label == choice else rest
    return {
        "model": model,
        "answers": {
            question: {
                "type": "choice",
                "choice": choice,
                "probabilities": probabilities,
            }
        },
    }


def _extract_routing_description(state):
    paragraphs = state.split("\n\n")
    if len(paragraphs) >= 3:
        return "\n\n".join(paragraphs[1:-1]).strip()
    return state.strip()


def _judge_profile(state, model):
    description = _extract_routing_description(state)
    total = 0
    matched = False
    for match in PROCESS_NOUN_RE.finditer(description):
        token = match.group("count").lower()
        value = int(token) if token.isdigit() else WORD_NUMERALS.get(token, 0)
        if value > 0:
            total += value
            matched = True

    if not matched:
        return _build_choice_reply(model, "profile", ROUTING_LABELS, "other", 0.85)
    if total <= 2:
        choice = "lean"
    elif total <= 12:
        choice = "standard"
    else:
        choice = "roomy"
    return _build_choice_reply(model, "profile", ROUTING_LABELS, choice, 0.90)


def _extract_scoring_facts_paragraph(state):
    paragraphs = state.split("\n\n")
    if len(paragraphs) >= 3 and paragraphs[0].startswith(
        "A furnishing tool holds a queue of requests waiting for port ranges."
    ):
        return paragraphs[1]
    return paragraphs[0]


def _judge_score(state, model):
    facts_para = _extract_scoring_facts_paragraph(state)
    draw_match = re.search(r"a draw of (\d+) ranges\.", facts_para)
    standing_match = re.search(r"Waits already standing, (\d+)\.", facts_para)
    if not draw_match or not standing_match:
        return _build_choice_reply(model, "score", SCORE_LABELS, "other", 0.85)

    draw = int(draw_match.group(1))
    standing = int(standing_match.group(1))

    same_draw_match = re.search(
        rf"Standing for a draw of {draw} ranges?, (\d+)\.", facts_para
    )
    same_draw = int(same_draw_match.group(1)) if same_draw_match else 0

    no_free_run = "No run stands free in the pool." in facts_para
    bound_match = re.search(
        r"The request carries a wait bound of (\d+) seconds\.", facts_para
    )

    if draw >= 4:
        score = 6
    elif draw >= 2:
        score = 4
    else:
        score = 2

    if no_free_run:
        score += 1
    score += min(2, same_draw)
    if standing >= 3:
        score += 1

    if bound_match:
        bound_seconds = int(bound_match.group(1))
        if bound_seconds <= 60:
            score += 2
        elif bound_seconds <= 300:
            score += 1

    clamped = max(1, min(10, score))
    return _build_choice_reply(model, "score", SCORE_LABELS, str(clamped), 0.85)


def main():
    raw = sys.stdin.buffer.readline()
    if not raw.strip():
        return 1
    try:
        document = json.loads(raw.decode("utf-8"))
    except ValueError:
        return 1
    if not isinstance(document, dict):
        return 1

    model = document.get("model")
    if not isinstance(model, str) or not model:
        model = "jev-1.13.0"
    questions = document.get("questions")
    state = document.get("state")
    if not isinstance(questions, dict) or not isinstance(state, str):
        return 1

    if "profile" in questions:
        reply = _judge_profile(state, model)
    elif "score" in questions:
        reply = _judge_score(state, model)
    else:
        return 1

    sys.stdout.write(json.dumps(reply, sort_keys=True) + "\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
