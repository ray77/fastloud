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
loudnorm ruft im dynamischen Modus pro 100-ms-Frame `ff_ebur128_loudness_shortterm` für den Eingang
auf (af_loudnorm.c:546), für den Ausgang nur solange `above_threshold == 0` (af_loudnorm.c:549–558;
Korrektur 2026-12-13, siehe docs/loudnorm-algorithm.md) – jedes Mal 3 s × 192 000 × Kanäle
Multiply-Adds neu, mit einer einzigen seriellen Abhängigkeitskette (latenzgebunden).

Folgerungen für Stufe 3/4 (noch zu verifizieren):
* Bitgenau beschleunigbar: Kanäle sind unabhängige Akkumulatoren ⇒ SIMD über Kanäle, Reihenfolge je Kanal unverändert.
* Die Eingangs-Fenstersummen hängen nur vom (bekannten) Eingangssignal ab ⇒ können vorab und parallel
  über Threads berechnet werden; nur die Ausgangsseite ist an die sequentielle Gain-Kette gebunden.
* Laufende Summen (Prefix-Sums) wären schneller, ändern aber die Rundung ⇒ nur als nicht-strikte Option.

## M5 – Baseline-Benchmarks und Profil mit Symbolen (2026-12-13)
Werkzeuge: `fastloud benchmark`, `scripts/bench.py` (Rohdaten `work/bench/20261213-183023-baseline-engine`,
`…-184311-baseline-e2e`, `…-185624-baseline-linear`), `scripts/profile.py` mit eigenem FFmpeg-Build
(`scripts/build-ffmpeg.sh`, `-Os` wie Homebrew, mit Symbolen; bitidentisch zu Homebrew, siehe D9).
Apple M1 (4 Performance- + 4 Effizienzkerne), je 1 Aufwärm- + 3 Messläufe, Median.
**Einschränkung:** Andere Programme des Nutzers liefen (Load 1,6–5,9, ~60 % CPU frei); Streuung meist
< 5 %, einzelne Ausreißer bis 42 %. Größenordnungen belastbar, Einzelprozente nicht.

### Stufen (120 s Audio im Speicher, AC3 5.1 48 kHz, I=-16/LRA=11/TP=-1.5)
| Stufe | testmovie1 | testmovie2 | testmovie3 | Anteil an `chain` |
|---|---|---|---|---|
| decode (AC3) | 0,13 s | 0,17 s | 0,19 s | – |
| up (fltp 48k → dbl 192k) | 0,74 s | 0,75 s | 0,76 s | 6 % |
| loudnorm (dynamisch, 192k) | 9,17 s | 9,54 s | 9,81 s | 77 % |
| down (dbl 192k → fltp 48k) | 1,85 s | 2,34 s* | 1,89 s | 16 % |
| chain (= up + loudnorm + down) | 12,08 s | 12,46 s | 12,21 s | 100 % (≈ 10× Echtzeit) |
| ffmpeg-CLI decode + chain | 12,65 s | 12,59 s | 12,20 s | FastLoud ±3 % |

\* Ausreißer (Streuung 42 %). Eigener FFmpeg-Build gegenüber Homebrew: ±1–9 %, innerhalb des Rauschens.
Linearer Modus (testmovie1, I=-24/LRA=25/TP=-2): Stufe `linear` 1,14 s (≈ 105× Echtzeit).

### Ende zu Ende (`fastloud IN OUT`, 2 Pässe, Quellcodec AC3)
| Clip | FastLoud (Pass 1 + 2) | ffmpeg-CLI (Pass 1 + 2) |
|---|---|---|
| testmovie1 (1 Audiospur), dynamisch | 25,6 s (10,7 + 14,9) | 25,2 s (11,0 + 14,1) |
| testmovie2 (2 Audiospuren) | 26,6 s (12,0 + 14,6) | 26,7 s |
| testmovie3 (2 Audiospuren) | 27,3 s (12,4 + 14,9) | 27,7 s |
| testmovie1, linear (I=-24/LRA=25/TP=-2) | 12,7 s (10,7 + **1,94**) | 12,1 s (10,8 + **1,25**) |

* Pass 2 (dynamisch) ist teurer als Pass 1: mit `measured_thresh` bleibt die 3-s-Kurzzeitmessung des
  Ausgangs länger aktiv (`above_threshold == 0`), Profil unten: 44 % statt 37 %.
* **Linearer Pass 2 1,94 s vs. 1,25 s:** die Filterarbeit ist gleich schnell (ffmpeg `-f null` 1,23 s,
  FastLoud decode + linear 1,23 s). Das ffmpeg-CLI encodiert in einem eigenen Thread (AC3-Encode
  ≈ 0,6 s / 120 s vollständig überlappt); FastLoud dekodiert, filtert und encodiert pro Stream
  nacheinander in einem Thread. ⇒ Encoder in eigenen Thread (bitneutral).
* Mehrere Audiospuren laufen bereits parallel (2 Kerne bei testmovie2/testmovie3).

### Profil mit Symbolen (Anteil an beschäftigten Samples)
| Funktion | Pass-1-artig (chain) | Pass 2 dynamisch | Pass 2 linear |
|---|---|---|---|
| `ebur128_calc_gating_block` (Fenster-Quadratsummen, gesamt) | 55,0 % | 59,4 % | 48,8 % |
| – davon 3-s-Kurzzeit (`ff_ebur128_loudness_shortterm`, inkl.) | 36,7 % | 43,7 % | ~0 |
| – davon 400-ms-Blöcke und 3-s-LRA-Fenster (in `add_frames`) | ~18 % | ~16 % | ~49 % |
| `ebur128_filter_double` (K-Filter, Ein- und Ausgang) | 16,4 % | 14,0 % | 45,5 % |
| `resample_common_double` (192k → 48k, C) | 15,1 % | 13,6 % | – |
| Hochrechnen 48k → 192k (NEON) | 5,7 % | 4,1 % | – |
| Limiter (`true_peak_limiter`, `detect_peak`) | 3,5 % | 2,6 % | – |
| Formatkonvertierungen, `filter_frame`, Rest | ~4 % | ~4 % | ~5 % |

Bestätigt die Modellrechnung in docs/loudnorm-algorithm.md §4.2: die seriellen FMA-Ketten der
Fenstersummen sind der Engpass, danach K-Filter und Rückkonvertierung. Im linearen Modus ist die
gesamte loudnorm-Arbeit reine Statistik (Audio = Eingang × Konstante).

## M6 – Stufe 4: `native` gegen `reference` und FFmpeg (2026-12-13)
Binary: eingefroren aus Commit 50e7e88 (`work/verify/fastloud-50e7e88`), beide Backends aus demselben
Binary. Rohdaten `work/bench/20261213-203124-stage4-native`, Logs `work/verify/`.

### Bitvergleich (ffref, `--backend native`)
| Prüfung | Ergebnis |
|---|---|
| 3 Ausschnitte, 2 Pässe dynamisch (I=-16/LRA=11/TP=-1.5) | identisch |
| testmovie1 linear (I=-24/LRA=25/TP=-2), testmovie2 1 Pass (I=-14/LRA=5/TP=-1) | identisch |
| synthetische Suite (`synth.py`) | 119 identisch, 6 erwartete Abweichungen (XFAIL), 0 Fehler |
| **ganze Filme**: testmovie1 (1 Audiospur), testmovie2 und testmovie3 (je 2 Audiospuren) | **identisch** – Pass-1- und Pass-2-Statistik und PCM-SHA-256 jeder Audiospur, Paketdaten aller Ausgabestreams, Audio-Zeitstempel, Dispositionen/Tags/Codecs, Kapitel, globale Tags |

Gegenprobe `--backend reference` mit demselben Binary: Ausschnitte und Suite ebenfalls identisch.
Die Filmlaufzeiten (drei Filme und FFmpeg parallel) sind **keine** Geschwindigkeitsmessung.

### Geschwindigkeit (120 s Audio, Stufen im Speicher; je 1 Aufwärm- + 3 Messläufe)
**Einschränkung:** Messung unter Last – macOS `mediaanalysisd` belegte ~2 Kerne, Load 3,4 beim Start
und bis 19 am Ende (das Skript hatte 30 min vergeblich auf Load < 1,5 gewartet). Angegeben ist darum
das **Minimum** der drei Läufe; Mediane streuen bis 40 %. Belastbar sind nur die über alle Clips und
Läufe gleichgerichteten Unterschiede.

| Stufe (Minimum, s) | testmovie1 ref / native | testmovie2 ref / native | testmovie3 ref / native | Tendenz native |
|---|---|---|---|---|
| up (fltp 48k → dbl 192k) | 0,754 / 2,077 | 0,740 / 2,153 | 0,757 / 2,075 | **≈ 2,8× langsamer** |
| loudnorm (dynamisch, 192k) | 9,726 / 8,904 | 9,346 / 9,321 | 9,614 / 8,663 | gleichauf bis ~10 % schneller |
| down (dbl 192k → fltp 48k) | 2,152 / 2,105 | 1,862 / 2,112 | 1,857 / 2,123 | ≈ 13 % langsamer |
| chain | 12,448 / 12,929 | 12,023 / 13,063 | 12,303 / 13,307 | ≈ 4–9 % langsamer |
| e2e (2 Pässe, AC3) | 25,641 / 26,745 | 26,938 / 32,478 | 26,533 / 27,869 | im Rauschen, eher langsamer |

ffmpeg-CLI decode + chain (Median): 11,99 / 12,50 / 12,94 s – wie in M5 auf Höhe von `reference`.

* `up`: Der native Upsampler bildet die Rechenreihenfolge des NEON-Kernels von libswresample
  (4 Spuren, je zwei `fmla`, `(a0+a1)+(a2+a3)`) skalar nach; libswresample nutzt echte
  NEON-Assembly. Mit `std::arch`-Intrinsics in derselben Reihenfolge ist das bitneutral behebbar.
* `loudnorm`: Der reine Port ist ohne Optimierung bereits gleich schnell wie der C-Code.
* Fazit: Stufe 4 liefert Bitgleichheit, noch keine Beschleunigung (wie geplant: erst treu portieren,
  dann optimieren). `auto` bleibt deshalb `reference` (D11).
