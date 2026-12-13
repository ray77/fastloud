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

Zusätzlich `fastloud pcm` gegen `ffmpeg ... -c:a pcm_f64le/pcm_f32le -ar 48000`: SHA-256 identisch.

Laufzeiten aus denselben Läufen (2 min Audio, gleiche Maschine):

| Clip | FastLoud Pass 1 / Pass 2 | FFmpeg Pass 1 | FFmpeg Pass 2 (+ PCM-Hash-Ausgabe) |
|---|---|---|---|
| testmovie1 dynamisch | 11,0 / 16,4 s | 10,8 s | 18,9 s |
| testmovie2 (2 Spuren parallel) | 12,6 / 15,6 s | 13,4 s | 23,8 s |
| testmovie1 linear | 10,7 / 2,2 s | 11,6 s | 1,3 s |

Erwartungsgemäß ist Stufe 1 so schnell wie FFmpeg (gleicher Filtercode). Auffällig und für Stufe 3
vorgemerkt: der **lineare Pass ist bei FastLoud langsamer** (2,2 s vs. 1,3 s, inkl. `--hash-pcm`).

## M3 – Ganzer Film
Siehe Abschnitt wird nach Abschluss des Laufs ergänzt.
