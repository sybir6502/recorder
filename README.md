# recorder

Wielościeżkowy magnetofon i mikser dla zespołu grającego w sieci LAN - Rust, Linux,
PipeWire/JACK. Muzycy (looper albo dowolny program przez `lanbridge`) wysyłają dźwięk do
recordera; realizator nagrywa 16 ścieżek, miksuje i odsyła każdemu jego miks odsłuchowy.

Status: **etap 3** - protokół audio (`crates/netaudio`), mostek JACK ↔ sieć
(`crates/lanbridge`), DSP (`crates/dsp`), silnik nagrywania i miksera (`crates/engine`)
i aplikacja `recorder` z oknem. Założenia i plan: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
protokół: [docs/PROTOCOL.md](docs/PROTOCOL.md).

## Wymagania

Rust (stable), nagłówki JACK (`libjack-jackd2-dev`) i `pipewire-jack`.

## lanbridge

Wysyła wejścia (porty `in_N`) na inny komputer i odtwarza odebrany strumień na `out_N`.
Porty łączysz w qpwgraph z dowolnym programem; bez `--no-connect` mostek sam podłącza
pierwsze wejścia i wyjścia karty.

```bash
cargo build --release
```

Komputer A (gitara, 192.168.1.10) wysyła 2 kanały do B i słucha tego, co przyśle B:

```bash
pw-jack target/release/lanbridge --send 192.168.1.20:9500 --inputs 2
```

Komputer B (192.168.1.20) odwrotnie:

```bash
pw-jack target/release/lanbridge --send 192.168.1.10:9500 --inputs 2
```

Bufor odbioru mostek dobiera sam do kwantu JACK obu stron (także gdy PipeWire zmieni go
w trakcie). Opcje: `--listen 0.0.0.0:9500` (adres odbioru), `--outputs 2`, `--buffer-ms 2`
(zapas na wahania sieci; na Wi-Fi 20-30), `--format f32|s24`,
`--latency <próbki>` (opóźnienie wejście+wyjście do pola `heard`; domyślnie wg JACK),
`--name <nazwa muzyka>` (domyślnie nazwa komputera), `--no-connect`, `--no-gui`, `--quiet`.

Mostek otwiera okno: na górze stan połączenia, po lewej dwa suwaki - „Miks” (to, co
przysyła drugi komputer albo recorder) i „Ja” (własne wejścia od razu na wyjście, bez
opóźnienia sieci; 0 dB = słyszysz siebie). Gdy mostek gra z recorderem, po prawej jest
lista ścieżek z Twojego miksu odsłuchowego: każdą możesz przyciszyć (do -30 dB) albo
wyłączyć, „Wszystko jak u realizatora” cofa zmiany. Własne ścieżki są wyszarzone - te
słyszysz suwakiem „Ja”.

Bez ekranu (`--no-gui`) mostek co sekundę wypisuje w terminalu: pakiety/s i pasmo, wypełnienie bufora i jego cel, różnicę
zegarów kart (ppm), zgubione i spóźnione pakiety, braki ramek, ramki ukryte (zgubione
fragmenty są zastępowane powtórzeniem dźwięku sprzed luki, bez trzasków), ponowne
synchronizacje, RTT i xruny. Przez pierwsze 0,25 s po przyjściu strumienia wyjście jest wyciszone (ustawianie
bufora).
Przy stałym `braki` i `resync` (nie rosną) połączenie jest czyste.

Wątki sieciowe mostek uruchamia z priorytetem czasu rzeczywistego (przez rtkit albo
bezpośrednio); jeśli się nie da, ostrzega przy starcie. Naprawa: `sudo usermod -aG pipewire
$USER`, potem wyloguj się i zaloguj ponownie.

Wskazówki: kabel zamiast Wi-Fi, mały kwant (np. 48 kHz, 64-128 ramek); częstotliwości na
obu komputerach muszą być równe (mostek ostrzega). Obie strony muszą mieć tę samą wersję
protokołu (pakiety innej wersji są odrzucane).

## recorder

Nagrywa i miksuje do 16 ścieżek z wejść karty i z sieci (od `lanbridge` albo loopera):

```bash
pw-jack target/release/recorder ~/Nagrania/proba
```

Katalog sesji powstaje sam, razem z plikiem `session.json`. Przycisk „Wyczyść…” obok nazwy sesji
zaczyna ją od nowa (po potwierdzeniu): nagrania trafiają do kosza, skąd można je odzyskać,
a miks, efekty, odsłuchy i zakres wstawki wracają do domyślnych. Przypisanie wejść zostaje. Domyślnie ścieżki 1-2 to
pierwsze wejścia karty, a ścieżki 3-10 to strumienie stereo z sieci: port 9501 → ścieżki 3-4,
9502 → 5-6, 9503 → 7-8, 9504 → 9-10. Muzyk wysyła więc na `adres-recordera:9501` itd.,
np. `lanbridge --send 192.168.1.20:9502 --inputs 2`. Przypisanie zmienisz w `session.json`.

Okno:

- **Na górze**: transport - ⏮ (na początek), ▶/■ (odtwarzanie, spacja), Nagrywaj (R),
  zegar utworu; pod spodem suwak osi czasu (przeciągnięcie przewija); stan wejść
  sieciowych i ostrzeżenia. Nagrywaj w stopie zaczyna od bieżącego miejsca i od razu
  odtwarza to, co już nagrane - tak się dogrywa kolejne ścieżki. Jak w magnetofonie:
  przy odtwarzaniu ścieżki grają swoje nagrania (także uzbrojone), a wejście na żywo
  słychać w stopie i na nagrywanych ścieżkach podczas nagrywania.
- **Wstawka** (punch-in): „Od tu” (I) i „Do tu” (O) ustawiają zakres w bieżącym miejscu,
  przycisk z czasami go włącza i wyłącza (zakres widać na osi czasu na czerwono).
  Nagrywaj zaczyna wtedy 2 s przed zakresem i kończy 0,5 s po nim; uzbrojone ścieżki
  słychać na żywo tylko w zakresie, a poza nim ich dotychczasowe nagranie. Nowe nagranie
  zastępuje stare tylko w zakresie, z płynnym przejściem na granicach. Usunięcie bloku
  wstawki z osi czasu cofa wstawkę.
- **Konsola / Oś czasu** (przełącznik pod wstawką): oś czasu pokazuje wiersz na ścieżkę
  z nagraniami jako blokami (z przebiegiem fali). Każde nagrywanie dodaje nowe bloki na
  nagrywanych ścieżkach; nowszy blok przykrywa starszy tam, gdzie się nakładają.
  - przeciągnięcie bloku przesuwa go po osi (z klawiszem Shift całe podejście, żeby
    ścieżki nagrane razem się nie rozjechały);
  - prawy przycisk na bloku: „Usuń z osi” (nagranie zostaje na dysku), „Na wierzch”;
  - prawy przycisk w pustym miejscu wiersza: wstawia z powrotem dowolne podejście tej
    ścieżki w jego pierwotnym miejscu;
  - kliknięcie w tło przenosi tam odtwarzanie;
  - Ctrl+kółko powiększa wokół myszy (aż do milisekund), suwak wokół głowicy, „Całość”
    pokazuje cały utwór; suwak „wysokość” zmienia wysokość wierszy, a kliknięcie nazwy
    ścieżki powiększa tylko ją;
  - przeciągnięcie krawędzi bloku przycina go od początku albo od końca;
  - S dzieli zaznaczony blok w miejscu głowicy (bez zaznaczenia: bloki klikniętej
    ścieżki); podzielone części grają dalej bez żadnej zmiany brzmienia;
  - przeciągnięcie po tle zaznacza fragment czasu na jednej albo kilku ścieżkach. Prawy
    przycisk w zaznaczeniu: „Przytnij do zaznaczenia”, „Wytnij zaznaczony fragment”
    (Delete), „Kopiuj” (Ctrl+C), „Podziel na granicach”, „Ustaw jako zakres wstawki”.
    Escape zdejmuje zaznaczenie;
  - etykiety: „Dodaj etykietę tutaj” w menu pod prawym przyciskiem (na bloku albo w pustym
    miejscu) albo L (w miejscu głowicy, na klikniętej ścieżce) dodaje notatkę - pomarańczowy
    kwadracik u góry wiersza; po najechaniu pokazuje tekst. Kliknięcie otwiera edycję
    (Zapisz - także Ctrl+Enter, Usuń, Anuluj), przeciągnięcie przesuwa, a prawy przycisk
    daje „Edytuj…” i „Usuń etykietę”. Etykiety zapisują się w sesji;
  - kliknięcie zaznacza blok; Ctrl+C kopiuje go (w menu także „Kopiuj całe podejście”),
    Ctrl+V wkleja w miejscu głowicy na ścieżkę klikniętą ostatnio (można więc powielić
    fragment na innej ścieżce), Ctrl+D powiela blok zaraz za nim, Delete usuwa go z osi.
    W menu pustego miejsca jest też „Wklej tutaj”. Kopia nie zajmuje miejsca na dysku -
    gra ten sam plik.
- **Konsola**: pasek na ścieżkę:
  - przycisk ● uzbraja ścieżkę do nagrywania;
  - pasek pod nim to poziom nagrywanego sygnału z lampką przesterowania;
  - wzmocnienie wejściowe i odwrócenie fazy (Ø);
  - bramka szumów: G włącza ją, obok jest próg (−80…−10 dB). Bramka wycisza ścieżkę,
    gdy sygnał jest cichszy od progu (szum, przesłuchy między frazami). G świeci na
    zielono, gdy przepuszcza, a ciemnieje, gdy wycisza. Działa w miksie i odsłuchach;
    nagranie zostaje bez zmian;
  - kompresor: C włącza go, obok próg (dBFS) i stosunek (np. 4:1 - 4 dB ponad progiem
    dają 1 dB). Ścisza głośne fragmenty i sam podnosi całość, żeby po włączeniu było
    podobnie głośno. Pomarańczowy pasek pod spodem pokazuje, ile ścisza. Nagranie
    zostaje bez zmian;
  - EQ otwiera korektor ścieżki;
  - panorama;
  - wysyłki na efekty: P (pogłos) i E (echo), w dB po suwaku; „–” to wyłączona,
    przeciągnięcie w górę ją włącza, dwuklik wyłącza;
  - M (wycisz), S (solo);
  - suwak ze wskaźnikiem po suwaku.

  Dwuklik zeruje suwak i panoramę. Master ma swój korektor, suwak i limiter, który
  nie przepuszcza nic ponad −1 dBFS.
- **Obok mastera**: powroty efektów, Pogłos i Echo - suwak, wyciszenie i „Ustaw”, które
  pokazuje ustawienia efektu na dole (pogłos: wielkość sali, czas, tłumienie wysokich;
  echo: czas, powtórzenia, barwa, ping-pong). Efekty słychać też w miksach odsłuchowych;
  w widoku „Odsłuch: <muzyk>” suwak powrotu ustawia ich poziom u tego muzyka.
- **Na dole**: korektor wybranego paska (albo ustawienia wybranego efektu):
  - wykres charakterystyki z uchwytami pasm 1-4: przeciąganie zmienia częstotliwość
    i wzmocnienie, kółko myszy szerokość, a dwuklik zeruje pasmo;
  - uchwyty HP i LP filtrów obcinających;
  - 10 pasm graficznych;
  - pola liczbowe pasm.

Każde podejście trafia do `take-NNN/track-NN.wav` (WAV float32, jeden plik na ścieżkę,
gotowe do otwarcia w DAW). Nagrania są „suche” (przed miksem) i wyrównane czasowo
(opóźnienie wejścia jest odejmowane). Miks zapisuje się w sesji sam.
Wyjścia `out_L`/`out_R` niosą miks i są podłączone do karty.
Każdy muzyk dostaje z powrotem swój miks odsłuchowy: miks główny bez własnych ścieżek
(siebie słyszy lokalnie). Przychodzi sam na wyjścia jego `lanbridge`, nic nie trzeba
ustawiać. Realizator poprawia go w konsoli: przełącznik „Odsłuch: <muzyk>” nad paskami
pokazuje suwaki jako wysyłki do miksu tego muzyka (dwuklik wraca do domyślnej, „Jak miks
główny” cofa wszystkie), a pod suwakiem widać przyciszenia ustawione przez muzyka.
Ustawienia odsłuchów zapisują się w sesji. Jego nagranie ląduje tam, gdzie grał względem tego, co słyszał, bez względu na
opóźnienie sieci.
Opcje: `--name`, `--no-connect`.
