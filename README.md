# Auenburg+ Hub

Läuft auf dem Rechner mit Emergency 4 und verbindet das Spiel mit einer [AUBLst](https://github.com/itshypax/AUBLst)-Leitstelle. Der Adapter liest, was die Mod in die `logfile.txt` des Spiels schreibt (Fahrzeuge, Einsätze, Krankenhäuser, Funkmeldungen), schickt es an den Server und schreibt die Befehle der Leitstelle in die Sync-Datei, die die Mod liest.

Eine einzelne `AUBPlusHub.exe`, ohne .NET und ohne Installation. Bis v2.5.0 hieß sie `AUBLstHub.exe`, bis v1.6.1 `AUBLstAdapter.exe`, bis v1.3.0 `emlst-adapter.exe`. Liegt sie noch unter einem dieser Namen, benennt sie sich beim Start selbst um, außer neben ihr liegt schon eine `AUBPlusHub.exe`.

Der Hub installiert und aktualisiert auch den Submod Auenburg+ (bis 0.1.9 "AUBMP Hypax Submod"). Sein Ordner heißt jetzt `Mods\AUBPlus`. Ein vom Hub installierter alter Ordner wird beim ersten Update dorthin umbenannt, geladen wird nur, was sich geändert hat.

## Mit der eigenen Mod ausliefern

1. `AUBPlusHub.exe` aus dem [neuesten Release](../../releases/latest) laden.
2. `example_config.cfg` als `config.cfg` neben die Exe legen und ausfüllen:
   - `mod_id` (oben und in `request_data`): die ID, unter der das Kartenbild der Mod beim Server liegt.
   - `map_bounds`: bei einer vollen Freeplay-Karte so lassen.
   - `server_path`: die API des Servers, z. B. `https://example.org/backend/api.php`. Meldet der Server dort die Adapter-API v1 (AUBLst ab November 2026), spricht der Adapter `adapter.php/v1` daneben an und schickt den Sitzungscode im Header statt in URL und Body. Andere Server bekommen weiter die `api.php?action=`-Aufrufe.
   - `sync_path`: die Datei, in die der Adapter Befehle schreibt, relativ zum Spielordner. Ohne Angabe `input.txt`.
   - `initial_data` (optional): wird direkt nach dem Verbinden einmal an `sync` geschickt.
3. Beides zusammen mit der Mod ausliefern.

## Benutzen

Beim ersten Start sucht der Adapter den Spielordner selbst: zuerst in den Ordnern über der Exe (so liefert eine Mod ihn aus), dann in allen Steam-Bibliotheken, dann in der Standardinstallation. Die Config nimmt er von neben der Exe, sonst aus `Mods`, aber nur eine, deren `mod_id` wie ihr Mod-Ordner heißt, denn unter diesem Namen startet das Spiel die Mod. Passen mehrere gleich gut, wählt man selbst.

Spielordner und Config lassen sich jederzeit selbst wählen (beides merkt sich der Adapter), optional eine PIN eintragen und "Code anfordern" drücken. Ab dann läuft die Verbindung. Code und Leitstellen-Link lassen sich kopieren, der Link auch direkt im Browser öffnen. "Spiel starten" startet `Em4.exe` (bei der Deluxe-Version `Em4Deluxe.exe`) mit der Mod. Wer Spielordner oder Config ändern will, trennt vorher; ein Neustart des Adapters ist dafür nicht nötig.

Unter den Einstellungen stehen Status und Log, beide einklappbar. Zugeklappt zeigt der Status in wenigen Worten, ob alles läuft oder was am dringendsten fehlt, und das Log nur seinen letzten Eintrag. Aufgeklappt gibt es das Adapter-Log und die rohen Zeilen aus der `logfile.txt` des Spiels.

Befehle der Leitstelle holt der Adapter jede Sekunde ab, aber nur, solange `Em4.exe` oder `Em4Deluxe.exe` läuft und die Mod sich in dieser Runde gemeldet hat. Hat gerade keine Leitstelle die Sitzung offen, sagt AUBLst ihm, dass alle fünf Sekunden reichen. Antwortet der Server nicht, fragt er ebenfalls nur alle fünf Sekunden. Was die Leitstelle schickt, während das Spiel zu ist, bleibt auf dem Server liegen und kommt nach dem nächsten Spielstart an. Lehnt der Server dieselben Spieldaten fünfmal ab, verwirft der Adapter sie und schreibt sie ins `error.log`, damit spätere Meldungen wieder durchkommen.

Beim Start schaut der Adapter, ob es auf GitHub ein neueres Release gibt, und lädt es im Hintergrund. Ist keine Sitzung offen, tauscht er seine Exe aus und startet neu; läuft gerade eine, wartet er bis zum Trennen. Config, Spielordner und Einstellungen bleiben dabei, wie sie sind. Wer noch v1.3.0 oder älter hat, holt sich die neue Exe einmal von Hand.

Fehler stehen im Log des Fensters und in `error.log` neben der Exe.

Solange eine Sitzung läuft, schickt der Adapter das Log des Fensters alle fünf Sekunden an den Server (`adapter_log`), dazu jedes Mal, ob das Spiel läuft, ob die Mod in einer Runde ist und seine Version. Daraus zeigt die Leitstelle in der Kopfzeile, ob Befehle gerade im Spiel ankommen können. Der Betreiber kann es dort 24 Stunden lang in der Betreiberansicht nachlesen, nach einem Absturz des Spiels 14 Tage. Vorher ersetzt der Adapter das Benutzerprofil in Pfaden (etwa `C:\Users\Name`) durch `~` und IP-Adressen durch `<IP>`. PIN, Spielernamen und die Zeilen aus der `logfile.txt` gehen dabei nicht mit, abgelehnte Spieldaten stehen nur im `error.log`. Ist der Server nicht erreichbar, hält der Adapter bis zu 500 Einträge zurück und versucht es später noch einmal.

Stürzt das Spiel ab, legt der Adapter dessen Log als `absturz-logfile.txt` neben die Exe. Läuft gerade eine Sitzung, schickt er außerdem die letzten 2 MB davon an den Server (`crash_log`), wo der Betreiber sie 14 Tage lang herunterladen kann. Benutzerprofile und IP-Adressen ersetzt er vorher wie oben, die Zeilen mit den Spielernamen lässt er weg.

Wer bisher den C#-Adapter benutzt hat, muss nichts neu einstellen: Spielordner und Config übernimmt der Hub beim ersten Start aus dessen Registry-Schlüssel (`HKCU\Software\EMLst`). Die Config merkt er sich danach getrennt, damit `EmLst.exe` aus AUBMP bei seiner eigenen bleibt.

## Entwickeln

```
cargo test
cargo run
```

`src/adapter.rs` enthält Logdatei, Sync-Datei und die Abfragen an den Server, `src/main.rs` das Fenster (egui). Ein Tag `v*` baut die Exe und hängt sie an ein Release, mit SHA-256 in den Release-Notes. Ist das Secret `VT_API_KEY` gesetzt (API-Schlüssel eines VirusTotal-Kontos), lädt der Workflow die Exe vorher zu VirusTotal hoch und verlinkt das Ergebnis.

Zum Bauen braucht es `rc.exe` aus dem Windows SDK, das der Exe das AUBLst-Symbol gibt.

Hervorgegangen aus dem C#-Adapter [Floko122/EMLstAdapter](https://github.com/Floko122/EMLstAdapter), Lizenz Apache 2.0. Die Icons sind [Phosphor Icons](https://phosphoricons.com) (MIT, siehe `assets/Phosphor-LICENSE.txt`).
