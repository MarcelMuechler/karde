# loglens

Rust-Bibliothek und CLI zur automatischen Strukturerkennung beliebiger textbasierter Logdateien.
Ziel: Datei rein, ohne Konfiguration strukturierte Events + Schema raus.

**Abgrenzung:** loglens *erkennt Struktur* (Format, Felder, Typen, Templates) und erzeugt strukturierte
Events. Alles, was aus bereits strukturierten Daten Schlüsse zieht (Statistik, Anomalien, Vergleich,
Korrelation), gehört in das spätere Projekt **loganalyze**. GUI/Suche gehören in den Viewer.
Binärformate (EVTX, journald-binär), Log-Shipping und VRL-Einbindung sind ausdrücklich nicht Teil.

## Arbeitsweise

- Planung liegt in GitHub: Issues, Meilensteine M0–M3, Projekt https://github.com/users/MarcelMuechler/projects/4
- Claude implementiert, der Nutzer reviewt. Kommunikation auf Deutsch.
- **Arbeit in Blöcken** von höchstens 5 Issues. Claude wählt die Issues selbst.
- Pro Block ein Branch `block-<n>` und ein PR. Pro Issue: Tests + Code, ein Commit.
- Commit-Nachricht: `#<nr>: <Kurzbeschreibung>` und `Closes #<nr>` im Body.
- Ist ein Issue zu grob oder ungenau: neue, präzisere Issues anlegen (Meilenstein setzen, zum Projekt
  hinzufügen) und das alte mit Verweis darauf schließen.
- Nach jedem Block: Zusammenfassung mit Begründung aller getroffenen Entscheidungen und ggf. Rückfragen
  (auch als PR-Beschreibung). **Keine Vorschläge für nächste Schritte.** Dann **stoppen**.
- Der Nutzer bestätigt oder korrigiert. Korrekturen werden als Issues eingepflegt. Erst nach Freigabe
  wird der PR gemergt und der nächste Block begonnen.

## Prinzipien

- **Lieber weniger interpretieren als falsch.** Unsicheres wird als Raw-Event bzw. mit niedriger
  Konfidenz ausgegeben, nie verworfen, nie geraten.
- **Originaldaten bleiben erhalten.** Limits und Normalisierung betreffen nur die Analyse.
- **Komponenten über Datengrenzen entkoppeln.** Template-Mining kennt weder Header noch Format.
  Traits erst, wenn es eine zweite Implementierung gibt.
- **Messen statt raten.** Erkennungsqualität wird gegen Benchmarks (Loghub) geprüft.
- **Abhängigkeiten sparsam.** Neue Crates nur, wenn sie deutlich mehr als ein paar Zeilen Code ersetzen.
  Schwere Abhängigkeiten (Parquet, KI) nur hinter Feature-Flags.

## Struktur

Ein Crate mit `lib` (Engine) und `bin` (CLI). Ein Workspace erst, wenn ein zweites Crate nötig wird.

- `src/model.rs` – Datenmodell: Source, Event, Schema, Template, Konfidenz
- `src/input.rs` – Eingabe (Datei, Pipe, stdin), Capabilities, Kompressionserkennung
- `src/lines.rs` – verlustfreier Zeilenleser mit Spans, Analyse-Limit, Raw-Fallback
- `src/main.rs` – CLI

## Befehle

```
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

CI (`.github/workflows/ci.yml`) führt alle drei auf Linux, Windows und macOS aus.
