"""Run one pinned reference parser on a file of pre-extracted messages."""

import csv
import importlib
import json
from pathlib import Path
import sys
import tempfile


def reference(algorithm, source):
    messages = source.read_text(encoding="utf-8").split("\n")[:-1]
    if algorithm == "Drain3":
        from drain3 import TemplateMiner

        miner = TemplateMiner()
        ids = [miner.add_log_message(message)["cluster_id"] for message in messages]
        for cluster_id in ids:
            yield miner.drain.id_to_cluster[cluster_id].get_template()
        return

    module = importlib.import_module(f"logparser.{algorithm}")
    options = {"logname": "unseen"} if algorithm == "Brain" else {}
    if algorithm in {"Drain", "Spell"}:
        options["keep_para"] = False
    with tempfile.TemporaryDirectory() as output:
        parser = module.LogParser(
            log_format="<Content>", indir=str(source.parent), outdir=output, **options
        )
        parser.parse(source.name)
        csv_options = {"escapechar": "\\"} if algorithm == "Brain" else {}
        with (Path(output) / f"{source.name}_structured.csv").open(
            encoding="utf-8", newline=""
        ) as handle:
            rows = list(csv.DictReader(handle, **csv_options))
        # Reject adapters that lose row identity (including identical messages).
        if [int(row["LineId"]) for row in rows] != list(range(1, len(messages) + 1)):
            raise ValueError("reference CSV does not preserve a unique input line ID")
        if [row["Content"] for row in rows] != messages:
            raise ValueError("reference CSV does not preserve the input messages")
        for row in rows:
            yield row["EventTemplate"]


if __name__ == "__main__":
    algorithm, source, output = sys.argv[1:]
    with Path(output).open("w", encoding="utf-8") as handle:
        for template in reference(algorithm, Path(source)):
            print(json.dumps(template), file=handle)
