import json
import sys
import tempfile
from pathlib import Path


def read_transcript_log(path: Path) -> str:
    """The spoken transcript only, without metadata, raw notes, or the notes link."""
    text = Path(path).read_text(encoding="utf-8")
    if text.startswith("---\n"):
        end = text.find("\n---\n", 4)
        if end != -1:
            text = text[end + 5:]
    text = text.split("\n## My raw notes\n", 1)[0]
    lines = [line for line in text.strip().splitlines() if not line.startswith("Notes: [[")]
    return "\n".join(lines).strip()


def transcript(r):
    with tempfile.TemporaryDirectory() as d:
        log = Path(d) / "log.md"
        log.write_text(r["log_text"], encoding="utf-8")
        return read_transcript_log(log)


if __name__ == "__main__":
    RUN = Path(sys.argv[1])
    items = []
    for f in sorted(RUN.glob("r*/results/*.json")):
        r = json.loads(f.read_text(encoding="utf-8"))
        rep = f.parent.parent.name
        tx = transcript(r)
        for c in r["chats"]:
            items.append({
                "type": "chat", "repeat": rep, "scenario": r["scenario"],
                "q": c["q"], "kind": c["kind"], "truth": c["truth"],
                "answer": c["answer"], "transcript": tx,
            })
        body = r["notes_text"].split("\n---\n", 1)[-1].split("\nRaw transcript: [[")[0]
        items.append({
            "type": "notes", "repeat": rep, "scenario": r["scenario"],
            "transcript": tx, "user_notes": r["notes_final"], "notes": body,
        })
    (RUN / "jev_inputs.json").write_text(json.dumps(items), encoding="utf-8")
    print(len(items))
