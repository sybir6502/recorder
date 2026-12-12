# Zasady projektu

- Rozmowa i dokumentacja po polsku; kod, komentarze i nazwy w kodzie po angielsku.
- Tylko Linux (Ubuntu), audio przez API JACK (w praktyce PipeWire). Bez cpal i bez Windows/macOS.
- Proste DSP (filtry biquad, korektor, delay, modulacje, interpolacja) piszemy sami - krótko,
  bez alokacji, z testami. Złożone algorytmy (pogłos wysokiej jakości, time-stretch, pitch)
  z gotowych bibliotek (`fundsp`, Signalsmith, Rubber Band), później hosting LV2.
- Architektura i plan etapów: `docs/ARCHITECTURE.md`; protokół sieciowy: `docs/PROTOCOL.md`.
  Aktualizuj je, gdy zmienia się projekt (protokół: także numer wersji).
- Biblioteki (`netaudio`, później `dsp`) są używane też przez looper (zależność z gita) -
  nie mogą zależeć od JACK ani UI i muszą mieć stabilne, udokumentowane API.

## Wątek audio (callback JACK i wszystko, co wywołuje)

- Zero alokacji, locków, I/O (także gniazd sieciowych), logowania i panik na danych
  wejściowych. Testy uruchamiają kod czasu rzeczywistego wewnątrz `assert_no_alloc`.
- Komunikacja z resztą programu tylko przez kolejki `rtrb`. Sieć obsługują osobne wątki;
  pakiety są dekodowane poza wątkiem audio i przekazywane jako gotowe struktury.
- Dane z sieci są niezaufane: każdy pakiet jest walidowany przy dekodowaniu, a kod czasu
  rzeczywistego znosi dowolne znaczniki czasu (skoki, duplikaty, kolejność).

## Przed commitem

`cargo fmt`, `cargo clippy --all-targets`, `cargo test` bez błędów i ostrzeżeń.
