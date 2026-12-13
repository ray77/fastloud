# Messergebnisse

Nur tatsächlich gemessene Werte. Hardware, falls nicht anders angegeben: Apple M1 (8 Kerne, 16 GB),
macOS, FFmpeg 9.0.2 (Homebrew), Release-Build. Zeiten sind Wanduhrzeit einzelner Läufe (keine Statistik
über Wiederholungen) – nur als Größenordnung zu lesen, bis der Benchmark-Harness existiert.

## M1 – Baseline FFmpeg-CLI (2026-12-13)
Quelle: `testmovie1.mkv`, deutsche AC3-5.1-Spur, erste 600 s.

| Lauf | Zeit | Faktor Echtzeit |
|---|---|---|
| nur Decodieren (`-f null`) | 0,82 s | ≈ 730× |
| loudnorm-Analyse (`I=-16:TP=-1.5:LRA=11`, `-f null`) | 56,0 s (user 54,0 s) | ≈ 10,7× |

⇒ loudnorm macht ≈ 98 % der Laufzeit aus und läuft praktisch auf einem Kern. Decodieren ist kein Engpass.

## M2 – Bitvergleich FastLoud Stufe 1 vs. FFmpeg-CLI (2026-12-13)
2-Minuten-Ausschnitte (Stream-Copy) der drei Samples, `scripts/ffref.py`.

| Clip | Spuren | Modus | Ergebnis |
|---|---|---|---|
| testmovie2 (ab 20:00) | 2× AC3 5.1, 3× ASS | 2-Pass, I=-16/LRA=11/TP=-1.5 (dynamisch) | identisch (11/11 Checks) |
| testmovie1 (ab 10:00) | 1× AC3 5.1, Kapitel | 2-Pass, dynamisch | identisch (8/8) |
| testmovie1 | | 2-Pass, I=-24/LRA=25/TP=-2 (**linear**) | identisch (8/8) |
| testmovie3 (ab 15:00) | 2× AC3 5.1, SRT + PGS, Kapitel | 2-Pass, dynamisch | identisch (11/11) |
| testmovie3 | | 1-Pass, dynamisch | identisch (9/9) |

Synthetische Suite (`scripts/synth.py`, 39 Fälle, 125 Läufe, je bis 20 s): Mono/Stereo/5.1/7.1,
22,05/44,1/48/96 kHz, AC3/E-AC3/AAC/FLAC/PCM s16/s24/Opus, MKV und MP4, Stille, 0,5/2,9/3,0/3,1 s,
−60 LUFS, übersteuert (TP +4,3 dBTP), linearer Modus, Mehrspur mit Video/SRT/Kapiteln; je 1- und 2-Pass
mit loudnorm-Standardzielen und I=-16/LRA=11/TP=-1.5:
**119 identisch, 6 erwartete Fehler (CLI scheitert identisch), 0 Abweichungen** (2026-12-13, nach den
Korrekturen in D7; der erste Lauf zeigte 69 Abweichungen in Paketierung/Zeitstempeln, PCM und Statistik
waren schon damals überall identisch).

Zusätzlich `fastloud pcm` gegen `ffmpeg ... -c:a pcm_f64le/pcm_f32le -ar 48000`: SHA-256 identisch.

Laufzeiten aus denselben Läufen (2 min Audio, gleiche Maschine):

| Clip | FastLoud Pass 1 / Pass 2 | FFmpeg Pass 1 | FFmpeg Pass 2 (+ PCM-Hash-Ausgabe) |
|---|---|---|---|
| testmovie1 dynamisch | 11,0 / 16,4 s | 10,8 s | 18,9 s |
| testmovie2 (2 Spuren parallel) | 12,6 / 15,6 s | 13,4 s | 23,8 s |
| testmovie1 linear | 10,7 / 2,2 s | 11,6 s | 1,3 s |

Erwartungsgemäß ist Stufe 1 so schnell wie FFmpeg (gleicher Filtercode). Auffällig und für Stufe 3
vorgemerkt: der **lineare Pass ist bei FastLoud langsamer** (2,2 s vs. 1,3 s, inkl. `--hash-pcm`).

## M3 – Ganzer Film: testmovie1 (2026-12-13)
`testmovie1.mkv`, 2:08:44 (7724,7 s), HEVC + 1× AC3 5.1 384 kbit/s, 36 Kapitel;
`scripts/ffref.py --lufs -16 --lra 11 --tp -1.5 --passes 2`.

Ergebnis: Pass-1- und Pass-2-Statistik, **PCM-SHA-256 des ganzen Films**, Paketdaten aller Streams,
Audio-Zeitstempel, Dispositionen/Tags und alle 36 Kapitel **identisch**. Einzige Abweichung im ersten
Lauf: globales `creation_time`-Tag (das CLI entfernt `creation_time`, `company_name`, `product_name`,
`product_version`); korrigiert und an einem Ausschnitt mit diesen Tags verifiziert.

| Lauf | Zeit | Faktor Echtzeit |
|---|---|---|
| FastLoud Pass 1 (Analyse) | 703,4 s | 11,0× |
| FastLoud Pass 2 (Normalisierung + Mux) | 891,5 s | 8,7× |
| FastLoud gesamt | 1594,9 s (26,6 min) | 4,8× |
| ffmpeg Pass 1 | 687,2 s | 11,2× |
| ffmpeg Pass 2 (+ zweite loudnorm-Instanz für den PCM-Hash, parallel) | 961,6 s | 8,0× |

Einschränkung: während FastLoud Pass 1 lief rund 10 min parallel die synthetische Suite. Die Zahlen
bestätigen nur die Größenordnung (Stufe 1 ≈ FFmpeg); belastbare Benchmarks folgen mit dem Harness.

## M4 – Erstes Profil des dynamischen Modus (2026-12-13)
`/usr/bin/sample` (6 s, 1 ms Intervall) auf `fastloud pcm` (testmovie1-120s, I=-16/LRA=11/TP=-1.5),
Homebrew-Bibliotheken ohne Symbole, Zuordnung per Bibliothek und Disassembly. Parallel lief ein
weiterer Prozess (Vollfilm-Validierung) – Anteile, keine absoluten Zeiten.

| Bereich | Anteil an CPU-Samples |
|---|---|
| libavfilter (loudnorm + ebur128) | 80,0 % |
| libswresample (48→192 kHz float, 192→48 kHz double) | 18,8 % |
| libavcodec (AC3-Decode) | ≈ 0 % |

Heißeste Schleife in libavfilter (Disassembly `ldr d3; fmadd d2,d3,d3,d2` mit Stride = Kanalzahl) ist
`ebur128_calc_gating_block` (ebur128.c:391–431): sequentielle Quadratsumme je Kanal über das Fenster.
loudnorm ruft im dynamischen Modus pro 100-ms-Frame `ff_ebur128_loudness_shortterm` für Ein- **und**
Ausgang auf (af_loudnorm.c:546, 555) – jedes Mal 3 s × 192 000 × Kanäle Multiply-Adds neu, mit einer
einzigen seriellen Abhängigkeitskette (latenzgebunden).

Folgerungen für Stufe 3/4 (noch zu verifizieren):
* Bitgenau beschleunigbar: Kanäle sind unabhängige Akkumulatoren ⇒ SIMD über Kanäle, Reihenfolge je Kanal unverändert.
* Die Eingangs-Fenstersummen hängen nur vom (bekannten) Eingangssignal ab ⇒ können vorab und parallel
  über Threads berechnet werden; nur die Ausgangsseite ist an die sequentielle Gain-Kette gebunden.
* Laufende Summen (Prefix-Sums) wären schneller, ändern aber die Rundung ⇒ nur als nicht-strikte Option.
