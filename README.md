# loglens

Automatische Strukturerkennung für beliebige textbasierte Logdateien – ohne Konfiguration.

> **Status:** frühe Entwicklung, noch nicht nutzbar.

Man übergibt loglens eine Logdatei. loglens erkennt Format, Felder, Datentypen und wiederkehrende
Nachrichten-Templates und gibt strukturierte Events samt Schema aus. Jede Erkennung trägt eine
Konfidenz; was nicht sicher erkannt wird, bleibt unverändert als Rohtext erhalten.

Geplant:

```
loglens inspect app.log                 # Was steckt in dieser Datei?
loglens parse app.log --output jsonl    # Strukturierte Events
loglens schema generate app.log         # Erkanntes Schema als wiederverwendbaren Parser speichern
loglens schema export schema.json --format grok|regex|vrl
```

## Abgrenzung

| Teil | Aufgabe |
|---|---|
| **loglens** (dieses Repo) | Struktur erkennen: Format, Felder, Typen, Templates, Multiline-Events |
| loganalyze (geplant) | Strukturierte Events auswerten: Statistik, Anomalien, Vergleich, Korrelation |
| Viewer (geplant) | Grafische Oberfläche, Timeline, Suche |

Nicht Teil von loglens: Binärformate (EVTX, journald-binär – dafür gibt es Textexporte wie
`journalctl -o json`), Log-Shipping und Collector-Funktionen.

## Entwicklung

Planung: [GitHub-Projekt](https://github.com/users/MarcelMuechler/projects/4)

```
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Lizenz

MIT, siehe [LICENSE](LICENSE).
