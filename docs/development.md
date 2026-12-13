# FastLoud – Entwicklung

Projektziel und Anforderungen: [`../Readme.md`](../Readme.md). Entscheidungen: [`decisions.md`](decisions.md).
Messwerte: [`measurements.md`](measurements.md). CLI-Referenzanalyse: [`ffmpeg-cli-audio-path.md`](ffmpeg-cli-audio-path.md).

## Stand

| Stufe (Readme §10) | Status |
|---|---|
| 1. Grundprogramm mit originalem Loudnorm | **fertig** – Referenz-Backend über libavfilter; bitidentisch zum CLI verifiziert (ganzer Film, 3 Ausschnitte, 39 synthetische Fälle) |
| 2. Referenztests und Benchmark-Tools | begonnen – `scripts/ffref.py`, `scripts/synth.py`, `pcmdiff`; Benchmark-Harness fehlt |
| 3.–10. | offen |

## Voraussetzungen

* Rust ≥ 1.90 (getestet 1.99.1)
* FFmpeg 9.0.x mit Shared Libraries und pkg-config (macOS: `brew install ffmpeg pkg-config`)
* libclang für bindgen (macOS: Command Line Tools)
* Python 3 für die Skripte (nur Standardbibliothek)

```bash
git clone --recurse-submodules https://github.com/ray77/fastloud.git
cargo build --release
```

Eigenes FFmpeg statt System-FFmpeg: `PKG_CONFIG_PATH=/pfad/zu/ffmpeg/lib/pkgconfig cargo build --release`.

## Aufbau

```
crates/fastloud-ffi   bindgen-Bindings an libavformat/-codec/-util/-filter/swresample
crates/fastloud       Bibliothek: Pipeline, Referenz-Backend (loudnorm via libavfilter), Mux, Probe
crates/fastloud-cli   Programm `fastloud`
tools/pcmdiff         bitweiser PCM-Vergleich (Streaming, SHA-256, Lokalisierung von Abweichungen)
scripts/ffref.py      Referenzvergleich FastLoud vs. ffmpeg-CLI
scripts/synth.py      synthetische Grenzfall-Suite (ruft ffref.py)
third_party/FFmpeg    fixierter FFmpeg-Quellstand n9.0.2 (Submodul, nur Referenz)
work/                 Testergebnisse und erzeugte Medien (nicht versioniert)
Samples/              Original-Testfilme (nicht versioniert, niemals verändern)
```

## Benutzung

```bash
fastloud input.mkv output.mkv --lufs -16 --true-peak -1.5 --lra 11   # 2 Passes, Quellcodec
fastloud input.mkv output.mkv --codec aac --bitrate 384k --passes 1
fastloud analyze input.mkv --lufs -16 --json
fastloud probe input.mkv
fastloud devices
fastloud pcm input.mkv out.f64 --audio 0 --format f64le --sample-rate 48000 --two-pass   # Validierung
```

Standardwerte der Zielparameter = loudnorm-Standardwerte (`I=-24`, `LRA=7`, `TP=-2`).
`--json` liefert einen maschinenlesbaren Bericht (Statistiken je Pass und Spur, Laufzeiten, PCM-Hash).
`--hash-pcm` berechnet SHA-256 der normalisierten PCM-Daten, `--dump-pcm DIR` schreibt sie zusätzlich raus.

Noch nicht umgesetzt (Readme §6): `demux`, `mux`, `benchmark`, Backends außer `reference`, nicht-strikter Modus.

## Validierung

```bash
python3 -I scripts/ffref.py work/clips/clip.mkv --lufs -16 --lra 11 --tp -1.5 --passes 2
```

Vergleicht Statistik (Pass 1 und 2), PCM-SHA-256, Paketdaten aller Ausgabestreams, Audio-Zeitstempel,
Tags/Dispositionen und Kapitel gegen das ffmpeg-CLI. Bericht unter `work/ref/<name>-<zeit>/report.json`.

Synthetische Grenzfälle erzeugen und alle prüfen (Ergebnis in `work/synth/summary.json`):

```bash
python3 -I scripts/synth.py            # erzeugt work/synth/*.mkv und vergleicht alles
python3 -I scripts/synth.py --no-generate --only flac,short
```

Abweichungen lokalisieren:

```bash
fastloud pcm IN a.raw --format f64le --sample-rate 48000 ...
ffmpeg -i IN -map 0:a:0 -af loudnorm=... -ar 48000 -c:a pcm_f64le -f f64le b.raw
pcmdiff a.raw b.raw --format f64le --channels 6 --rate 48000 --show 10
```

Kurze Testausschnitte ohne Neukodierung: `ffmpeg -ss 600 -t 120 -i Samples/X.mkv -map 0 -c copy work/clips/x-120s.mkv`.
