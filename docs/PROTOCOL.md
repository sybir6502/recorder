# Protokół audio (wersja 4)

Prosty protokół na UDP do przesyłania nieskompresowanego dźwięku w sieci LAN, z
dokładnymi znacznikami czasu. Implementacja: `crates/netaudio`.

## Pojęcia

- **Strumień**: N kanałów (1-64) od jednego nadawcy, identyfikowany losowym `stream`
  (u32, nowy przy każdym starcie nadawcy). Odbiornik po zmianie `stream` zaczyna od nowa.
- **Zegar nadawcy**: licznik ramek (u64) nadawcy - zegar ramek jego karty dźwiękowej
  (w JACK `last_frame_time` rozszerzony do 64 bitów). Biegnie też podczas xrunów, więc
  zgubiony cykl to luka w strumieniu, a nie przesunięcie zegara.
- **Blok**: ramki z jednego okresu JACK nadawcy. Blok trafia do jednego pakietu, a jeśli się
  nie mieści - do kilku pakietów z kolejnymi grupami kanałów (ten sam `timestamp`) i/lub
  kolejnymi odcinkami czasu. Ostatni pakiet bloku ma flagę „koniec bloku”: z odstępów między
  takimi pakietami odbiornik zna rozmiar bloku nadawcy.

## Format

Wszystkie liczby little-endian. Maksymalny rozmiar datagramu: 1472 bajty (MTU 1500 bez
fragmentacji IP).

Nagłówek wspólny (12 bajtów):

| Bajty | Pole | Opis |
|---|---|---|
| 0-1 | `magic` | `"NA"` |
| 2 | `version` | 4 (pakiety innej wersji są odrzucane) |
| 3 | `kind` | 1 Audio, 2 Nack, 3 Ping, 4 Pong, 5 Hello, 6 Tracks, 7 Announce, 8 Transport, 9 Tempo, 10 Sync |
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
| 38 | `flags` | bit 0: retransmisja; bit 1: ostatni pakiet bloku nadawcy |
| 39 | - | zarezerwowane (0) |
| 40- | dane | `frames × ch_count` próbek, ramka po ramce (przeplatane) |

Pakiet jest odrzucany, jeśli rozmiar danych nie zgadza się z nagłówkiem, `ch_first + ch_count
> channels` albo `frames`/`channels` są poza zakresem.

Mieści się: f32 - 358 próbek (np. 64 ramki × 5 kanałów), s24 - 477 próbek (64 × 7).
Większe bloki nadajnik dzieli na grupy kanałów.

### Nack (`kind` = 2) - etap 7

Prośba odbiorcy o retransmisję: `count` (u16), potem `count` × (`first_seq` u32, `len` u16).
Nadajnik trzyma historię kilku sekund pakietów i odsyła je z flagą retransmisji. Strumień
na żywo ich nie potrzebuje; nagrywanie uzupełnia nimi luki.

### Ping / Pong (`kind` = 3 / 4)

Ping: `sent` (u64, nanosekundy zegara monotonicznego pytającego). Pong odsyła ten sam
`seq` i `sent`. Służy do pomiaru czasu przejścia (RTT); synchronizacji nie potrzebuje, bo tę zapewniają
znaczniki czasu w strumieniu.

## Miks odsłuchowy

Recorder odsyła każdemu węzłowi jego miks (stereo, f32) z tego samego portu, na który
węzeł nadaje, na adres i port, z którego przychodzą pakiety węzła (tam też idą Tracks). Węzeł nie konfiguruje
nic więcej: jego odbiornik słucha na gnieździe, z którego nadaje. Znaczniki czasu miksu to
zegar recordera `T` (licznik ramek JACK rozszerzony do 64 bitów); pole `heard` w miksie jest
nieznane.

Węzeł wpisuje w swoje pakiety `heard` = `T` ramki miksu, którą odtwarzał `L` próbek przed
nagraniem danej ramki wejścia (`L` = opóźnienie wejście+wyjście węzła). Recorder w chwili
`T₀` odtwarza ze strumienia węzła ramkę o znanym `heard` = `H`; materiał ramki miksu `H`
pochodzi z osi czasu `H − D` (`D` = opóźnienie limitera miksu). Nagranie ścieżek węzła
dostaje więc opóźnienie `T₀ − H + D` i ląduje tam, gdzie muzyk grał względem tego, co
słyszał. Gdy `heard` jest nieznane albo większe niż 2 s, strumień jest nagrywany jak
wejście na żywo.

### Hello (`kind` = 5) i Tracks (`kind` = 6) - sterowanie

Wysyłane mniej więcej co sekundę i przy każdej zmianie, zawsze w całości (zgubiony
pakiet nic nie psuje). Nazwy: `len` (u8, ≤ 24) i 24 bajty UTF-8 (reszta zerami).

Hello, węzeł → recorder: `name` (nazwa muzyka/węzła), `count` (u8, ≤ 32), potem `count`
bajtów przyciszeń kolejnych ścieżek w jego miksie odsłuchowym: wartość `k` = −k/2 dB,
255 = wyłączona. Muzyk może tylko przyciszać.

Tracks, recorder → węzeł: `count` (u8, ≤ 32), potem `count` × (`flags` u8, nazwa):
bit 0 - ścieżka ma źródło (wejście albo nagrania na osi czasu), bit 1 - to ścieżka tego węzła (nie ma jej w jego miksie).

Pakiet o złej długości, nazwie dłuższej niż pole albo niepoprawnym UTF-8 jest odrzucany.

### Transport (`kind` = 8) - stan magnetofonu

Recorder → węzeł (na ten sam adres co Tracks), przy każdej zmianie i co 0,5 s: `flags`
(u8: bit 0 - odtwarza, bit 1 - nagrywa; nagrywanie ma też bit 0), `position` (u64, pozycja na osi czasu w ramkach),
`rate` (u32, Hz). Razem 25 bajtów. Węzeł pokazuje z tego lampkę nagrywania i zegar
(między wiadomościami może liczyć czas sam, gdy recorder odtwarza).

### Tempo (`kind` = 9) - tempo i metrum sesji

Recorder → węzeł, razem z Transport (co 0,5 s) i od razu po zmianie: `bpm_milli` (u32,
tempo × 1000, 20 000-300 000), `beats_per_bar` (u8, ćwierćnut w takcie, 1-16), `origin`
(u64, pozycja na osi czasu w ramkach, w której zaczyna się pierwszy takt; na razie 0),
`rate` (u32, Hz). Razem 29 bajtów. Wartości spoza zakresów - pakiet odrzucony.

### Sync (`kind` = 10) - oś czasu na zegarze miksu odsłuchowego

Recorder → węzeł, zaraz po każdym Transport: `flags` (jak w Transport), `position` (u64,
pozycja na osi czasu w ramkach), `clock` (u64, ramka zegara strumienia miksu odsłuchowego,
czyli pole `frame` jego pakietów Audio, w której ten miks niesie materiał z pozycji
`position`; opóźnienie limitera wyjść jest wliczone), `rate` (u32, Hz). Razem 33 bajty.
Podczas odtwarzania pozycja osi czasu w ramce strumienia `f` to `position + (f − clock)`.
Węzeł grający w rytm (automat perkusyjny) wie z historii odtwarzania, którą ramkę miksu
słychać w danym bloku, więc stawia nuty na osi czasu co do próbki; nagranie węzła
wyrównane po `heard` trafia wtedy dokładnie w te miejsca osi.

Dodane w wersji 4 bez zmiany numeru: węzły zbudowane wcześniej odrzucają nieznany
`kind` (w statystykach liczy się jako uszkodzony pakiet) i działają dalej, więc
recorder i węzły nie muszą być aktualizowane jednocześnie. Numer wersji rośnie tylko
przy zmianach, których starsza strona nie może bezpiecznie pominąć.

## Odnajdywanie recordera

### Announce (`kind` = 7)

Recorder rozgłasza co sekundę na adres `255.255.255.255`, port UDP **9499**
(`DISCOVERY_PORT`): `name` (nazwa projektu), `rate` (u32, Hz), `count` (u8, ≤ 16), potem
`count` × (`port` u16, `channels` u8, `flags` u8, nazwa): wejścia sieciowe recordera.
`flags` bit 0 - wejście zajęte (strumień przyszedł w ciągu ostatnich 3 s), a nazwa to
wtedy nazwa muzyka z jego Hello. Adres recordera to adres nadawcy datagramu.

Węzeł (np. `acompanion`) słucha na porcie 9499, wybiera wolne wejście (albo to, które
zajmuje pod swoją nazwą - po ponownym uruchomieniu) i nadaje na `adres:port`. Strumień
może mieć mniej kanałów niż wejście: brakujące ścieżki są ciche (np. sam mikrofon na
wejściu stereo).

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
- **Bufor (`target`)** liczy się od najszybszych pakietów i odbiornik dobiera go sam:
  `target = zapas + blok nadawcy + własny blok`. Blok nadawcy wynika z flag końca bloku
  (najkrótszy z 8 ostatnich odstępów; zgubiony pakiet tylko wydłuża jeden odstęp), zanim
  się pojawią - przyjmowany jest równy własnemu. Użytkownik podaje tylko zapas na wahania
  sieci (`ReceiverConfig::margin_frames`). Dodane opóźnienie ≈ `target` − pół bloku nadawcy
  + 16 ramek interpolatora.
- **Start i zmiana bloków**: po starcie strumienia (i po resynchronizacji) wyjście jest
  wyciszone przez jedno okno pomiaru (0,25 s), a pozycja odtwarzania jest ustawiana tak, by
  szczytowe wypełnienie było równe celowi - także gdy reszta bloku nadawcy przychodzi po
  pierwszym bloku odbiorcy. Gdy cel zmieni się o ponad 25 % (np. PipeWire zmienił kwant),
  odbiornik wyrównuje się tak samo od nowa, zamiast powoli dochodzić regulatorem.
- **Dowolny zegar nadawcy**: pozycje wewnątrz są przesunięte o 2³², więc odtwarzanie może
  zacząć się przed ramką 0 nadawcy (zegar od zera jest normalny); `heard` sprzed ramki 0
  jest nieznane.
- **Xrun odbiorcy**: pominięte cykle (luka w zegarze ramek) przesuwają odtwarzanie
  (`Receiver::skip`), żeby nie zbierać opóźnienia.
- **Utrata**: ramki, których nie ma, gdy interpolator ich potrzebuje (zgubione, spóźnione,
  zagłodzony bufor), są ukrywane (`conceal.rs`): odbiornik powtarza ostatni okres sygnału
  sprzed luki (okres z autokorelacji sumy kanałów, 2,5-15 ms), przez 10 ms w pełni, potem
  wycisza w 20 ms; gdy sygnał wraca - przejście krzyżowe 2,5 ms. Pakiety dla ramek już
  ukrytych są spóźnione. Każde miejsce pierścienia pamięta numer swojej ramki, więc nieaktualne
  dane nigdy nie są odtwarzane, a historia przed luką zostaje do ukrywania.
  Duży skok znaczników czasu albo długie zagłodzenie bufora = ponowna synchronizacja.
- **`heard` odtwarzania**: odbiornik pamięta `heard` najnowszego pakietu, który je ma, i
  przenosi je na pozycję odtwarzania (`Playout::heard`): oba zegary biegną ramka na ramkę
  (z dokładnością do ppm), a odległość to kilka milisekund.
- **Historia odtwarzania**: dla każdego bloku wyjścia zapisuje, którą pozycję zegara nadawcy
  wtedy odtwarzano. Węzeł liczy z niej `heard` dla swojego wejścia:
  `heard(t) = odtwarzane(t − L)`, gdzie `L` to opóźnienie wejście+wyjście węzła.
