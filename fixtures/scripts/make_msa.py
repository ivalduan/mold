#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.12.*"
# dependencies = ["gemmi==0.7.5"]
# ///
"""Build the committed `.a3m` alignment the MSA Query node's import path is tested on.

    uv run fixtures/scripts/make_msa.py

CI has no network, and the MSA Query node's `.a3m` import provider must be
provable offline (ADR-0014), so the repository needs one small alignment that a
test can read. This script builds it from fixture files that are **already
committed** -- no download, no MSA server, nothing sent anywhere:

  query   fixtures/egfr/receptor.cif      EGFR kinase domain, PDB 4WKQ chain A
  members fixtures/structures/1M17.cif    EGFR kinase domain + erlotinib
          fixtures/structures/4G5J.cif    EGFR kinase domain, a second construct

All three are the same protein deposited as different constructs, so the
alignment is real: same fold, different modelled boundaries and a handful of
engineered substitutions, which is exactly the gaps-and-insertions shape an
`.a3m` parser has to survive. It is *not* a homology search result -- four
sequences of one protein, not a profile -- and the fixture's README says so.

The query row must be byte-identical to what `mold_nodes::seq::sequence` reports
for `receptor.cif`, because the node refuses an alignment whose query is not its
own sequence. The one-letter table below is therefore a copy of
`crates/nodes/src/seq.rs`: residue groups in file order, waters skipped, and
anything else (a modified residue such as 4WKQ's S-oxidised Cys797, `CSX`) as
`X`. `tests/msa_a3m.rs` asserts the two agree, so a drift fails the build.

Alignment: Needleman-Wunsch, identity scoring, standard library only -- no
aligner dependency for four sequences of one protein.

Output (deterministic; re-running yields a byte-identical file):
  fixtures/egfr/receptor.a3m
"""

from __future__ import annotations

import gemmi

from _common import FIXTURES, write_text

OUT = FIXTURES / "egfr" / "receptor.a3m"

QUERY = ("egfr/receptor.cif", "A", "4WKQ_A")
MEMBERS = [
    ("structures/1M17.cif", "A", "1M17_A"),
    ("structures/4G5J.cif", "A", "4G5J_A"),
]

WRAP = 60

# A copy of `one_letter` in crates/nodes/src/seq.rs. `None` = a water, skipped.
WATERS = {"HOH", "WAT", "DOD"}
ONE_LETTER = {
    "ALA": "A", "ARG": "R", "ASN": "N", "ASP": "D", "CYS": "C",
    "GLN": "Q", "GLU": "E", "GLY": "G", "HIS": "H", "ILE": "I",
    "LEU": "L", "LYS": "K", "MET": "M", "PHE": "F", "PRO": "P",
    "SER": "S", "THR": "T", "TRP": "W", "TYR": "Y", "VAL": "V",
    "SEC": "U", "PYL": "O",
    "A": "A", "DA": "A", "C": "C", "DC": "C", "G": "G", "DG": "G",
    "U": "U", "DU": "U", "T": "T", "DT": "T",
}

MATCH, MISMATCH, GAP = 2, -1, -2


def sequence(relative: str, chain_name: str) -> str:
    """The chain's one-letter sequence, by mold's rule: residue groups in file
    order, waters skipped, anything unknown as `X`."""
    st = gemmi.read_structure(str(FIXTURES / relative))
    st.setup_entities()
    for chain in st[0]:
        if chain.name != chain_name:
            continue
        out = []
        for res in chain:
            name = res.name.strip().upper()
            if name in WATERS:
                continue
            out.append(ONE_LETTER.get(name, "X"))
        return "".join(out)
    raise SystemExit(f"{relative} has no chain {chain_name}")


def align(query: str, other: str) -> tuple[str, str]:
    """Needleman-Wunsch with identity scoring. Returns the two gapped rows."""
    n, m = len(query), len(other)
    # score[i][j] = best score for query[:i] against other[:j]; back[i][j] = the move.
    score = [[0] * (m + 1) for _ in range(n + 1)]
    back = [[0] * (m + 1) for _ in range(n + 1)]  # 0 diagonal, 1 up (gap in other), 2 left
    for i in range(1, n + 1):
        score[i][0] = i * GAP
        back[i][0] = 1
    for j in range(1, m + 1):
        score[0][j] = j * GAP
        back[0][j] = 2
    for i in range(1, n + 1):
        qi = query[i - 1]
        row, prev = score[i], score[i - 1]
        brow = back[i]
        for j in range(1, m + 1):
            diag = prev[j - 1] + (MATCH if qi == other[j - 1] else MISMATCH)
            up = prev[j] + GAP
            left = row[j - 1] + GAP
            best = diag
            move = 0
            if up > best:
                best, move = up, 1
            if left > best:
                best, move = left, 2
            row[j] = best
            brow[j] = move
    a, b = [], []
    i, j = n, m
    while i > 0 or j > 0:
        move = back[i][j]
        if move == 0:
            a.append(query[i - 1])
            b.append(other[j - 1])
            i, j = i - 1, j - 1
        elif move == 1:
            a.append(query[i - 1])
            b.append("-")
            i -= 1
        else:
            a.append("-")
            b.append(other[j - 1])
            j -= 1
    return "".join(reversed(a)), "".join(reversed(b))


def a3m_row(query_row: str, member_row: str) -> str:
    """One A3M line: uppercase where the query has a column, `-` for a deletion,
    lowercase for an insertion the query has no column for."""
    out = []
    for q, s in zip(query_row, member_row, strict=True):
        if q != "-":
            out.append(s.upper())
        elif s != "-":
            out.append(s.lower())
    return "".join(out)


def wrap(seq: str) -> str:
    return "\n".join(seq[i : i + WRAP] for i in range(0, len(seq), WRAP))


def main() -> None:
    query = sequence(QUERY[0], QUERY[1])
    lines = [
        "# EGFR kinase domain, three PDB constructs of one protein.",
        "# Generated offline by fixtures/scripts/make_msa.py from committed fixtures;",
        "# not a homology search. See fixtures/egfr/README.md.",
        f">{QUERY[2]} query ({QUERY[0]})",
        wrap(query),
    ]
    identities = []
    for relative, chain, name in MEMBERS:
        other = sequence(relative, chain)
        q_row, s_row = align(query, other)
        row = a3m_row(q_row, s_row)
        same = sum(1 for q, s in zip(q_row, s_row, strict=True) if q == s and q != "-")
        identities.append((name, len(other), same / len(query)))
        lines.append(f">{name} {relative} chain {chain}")
        lines.append(wrap(row))
    write_text(OUT, "\n".join(lines) + "\n")
    print(f"query {QUERY[2]}: {len(query)} residues, {len(MEMBERS) + 1} sequences")
    for name, length, identity in identities:
        print(f"  {name}: {length} residues, {identity:.1%} identity to the query")


if __name__ == "__main__":
    main()
