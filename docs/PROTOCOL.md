# Protokół audio (wersja 1)

Prosty protokół na UDP do przesyłania nieskompresowanego dźwięku w sieci LAN, z
dokładnymi znacznikami czasu. Implementacja: `crates/netaudio`.

## Pojęcia

- **Strumień**: N kanałów (1-64) od jednego nadawcy, identyfikowany losowym `stream`
  (u32, nowy przy każdym starcie nadawcy). Odbiornik po zmianie `stream` zaczyna od nowa.
- **Zegar nadawcy**: licznik ramek (u64) nadawcy - zegar ramek jego karty dźwiękowej
  (w JACK `last_frame_time` rozszerzony do 64 bitów). Biegnie też podczas xrunów, więc
  zgubiony cykl to luka w strumieniu, a nie przesunięcie zegara.
- **Blok**: ramki z jednego okresu JACK nadawcy. Blok trafia do jednego pakietu, a jeśli się
  nie mieści - do kilku pakietów z kolejnymi grupami kanałów (ten sam `timestamp`).

## Format

Wszystkie liczby little-endian. Maksymalny rozmiar datagramu: 1472 bajty (MTU 1500 bez
fragmentacji IP).

Nagłówek wspólny (12 bajtów):

| Bajty | Pole | Opis |
|---|---|---|
| 0-1 | `magic` | `"NA"` |
| 2 | `version` | 1 |
| 3 | `kind` | 1 Audio, 2 Nack, 3 Ping, 4 Pong |
| 4-7 | `stream` | identyfikator strumienia |
| 8-11 | `seq` | numer pakietu w strumieniu (zawija się); Ping/Pong: numer pingu |

### Audio (`kind` = 1)

| Bajty | Pole | Opis |
|---|---|---|
| 12-19 | `timestamp` | zegar nadawcy pierwszej ramki |
| 20-27 | `heard` | zegar **odbiorcy** (recordera), który muzyk słyszał, grając pierwszą ramkę; `u64::MAX` = nieznany |
| 28-31 | `rate` | nominalna częstotliwość próbkowania (Hz) |
| 32-33 | `frames` | liczba ramek (1-1024) |
| 34 | `channels` | liczba kanałów strumienia |
| 35 | `ch_first` | pierwszy kanał w pakiecie |
| 36 | `ch_count` | liczba kanałów w pakiecie |
| 37 | `format` | 0 = f32, 1 = s24 (3 bajty, ze znakiem) |
| 38 | `flags` | bit 0: retransmisja |
| 39 | - | zarezerwowane (0) |
| 40-41 | `block` | ramki w bloku nadawcy (okres JACK); blok może przyjść w kilku pakietach |
| 42-43 | - | zarezerwowane (0) |
| 44- | dane | `frames × ch_count` próbek, ramka po ramce (przeplatane) |

Pakiet jest odrzucany, jeśli rozmiar danych nie zgadza się z nagłówkiem, `ch_first + ch_count
> channels` albo `frames`/`channels` są poza zakresem.

Mieści się: f32 - 357 próbek (np. 64 ramki × 5 kanałów), s24 - 476 próbek (64 × 7).
Większe bloki nadajnik dzieli na grupy kanałów.

### Nack (`kind` = 2) - etap 7

Prośba odbiorcy o retransmisję: `count` (u16), potem `count` × (`first_seq` u32, `len` u16).
Nadajnik trzyma historię kilku sekund pakietów i odsyła je z flagą retransmisji. Strumień
na żywo ich nie potrzebuje; nagrywanie uzupełnia nimi luki.

### Ping / Pong (`kind` = 3 / 4)

Ping: `sent` (u64, nanosekundy zegara monotonicznego pytającego). Pong odsyła ten sam
`seq` i `sent`. Służy do pomiaru czasu przejścia (RTT); synchronizacji nie potrzebuje, bo tę zapewniają
znaczniki czasu w strumieniu.

## Odbiornik

- **Bufor**: pierścień ramek indeksowany zegarem nadawcy. Pakiety mogą przyjść w dowolnej
  kolejności; zbyt późne (już odtworzone) są liczone i odrzucane.
- **Odtwarzanie** czyta pierścień w ułamkowej pozycji `pos` (zegar nadawcy) z interpolacją
  sinc (32 współczynniki, okno Kaisera) i przesuwa ją o `ratio` na ramkę wyjścia.
- **Dopasowanie zegara**: regulator PI (pasmo 0,05 Hz) trzyma wypełnienie bufora na
  zadanym poziomie, zmieniając `ratio` (ograniczone do ±1000 ppm). Wypełnienie jest mierzone
  **w chwili przyjścia pakietu** (wątek sieciowy stempluje czas), a nie na granicy bloku -
  inaczej powolna zmiana fazy między okresami nadawcy i odbiorcy dawałaby piłę ±1 pakiet
  o okresie kilkunastu sekund. Z okna 0,25 s brane jest maksimum: wahania sieci tylko
  opóźniają pakiety, więc najszybsze pokazują prawdziwy rytm nadawcy.
  Czas bloków odbiorcy przechodzi przez filtr DLL (0,1 Hz), żeby spóźnione budzenie
  callbacku nie wyglądało jak zmiana wypełnienia. W symulacji: dryf ±150 ppm, wahania 2 ms,
  budzenie ±1 ms → `ratio` w granicach ±12 ppm (0,02 centa).
- **Bufor** = zapas na wahania sieci (`--buffer-ms`) + blok nadawcy (`block`) + własny
  blok odbiorcy - liczony od najszybszych pakietów, więc bufor nie wysycha między
  pakietami przy dowolnych okresach JACK po obu stronach. Dodane opóźnienie ≈ bufor −
  pół bloku nadawcy + 16 ramek interpolatora.
- **Xrun odbiorcy**: pominięte cykle (luka w zegarze ramek) przesuwają odtwarzanie
  (`Receiver::skip`), żeby nie zbierać opóźnienia.
- **Utrata**: brakujące ramki to cisza (ukrywanie strat - później). Duży skok znaczników
  czasu albo długie zagłodzenie bufora = ponowna synchronizacja.
- **Historia odtwarzania**: dla każdego bloku wyjścia zapisuje, którą pozycję zegara nadawcy
  wtedy odtwarzano. Węzeł liczy z niej `heard` dla swojego wejścia:
  `heard(t) = odtwarzane(t − L)`, gdzie `L` to opóźnienie wejście+wyjście węzła.
