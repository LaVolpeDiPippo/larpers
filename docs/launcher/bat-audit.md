# Audit dei launcher esistenti (branch mainv2)

Questa analisi segue il codice presente in mainv2 alla base del branch
feature/launcher-gui. I file BAT restano disponibili e non vengono rimossi.

## Catena di avvio

| File / righe | Cosa fa | Variabile, file o comando | Destinazione nel launcher |
|---|---|---|---|
| launcher/Start-Larp-GPU-Profile.bat:4 | Abilita i timestamp GPU per una sessione diagnostica | LARP_CARD_TIMES=1 | Pagina Prestazioni, interruttore Profiling GPU |
| launcher/Start-Larp-GPU-Profile.bat:5 | Richiede i dati D3D12 DRED | LARP_D3D12_DRED=1 | Interruttore diagnostica GPU |
| launcher/Start-Larp-GPU-Profile.bat:6 | Abilita il monitoraggio della sessione | LARP_SESSION_WATCH=1 | Monitoraggio runtime; resta distinto dal profilo GPU |
| launcher/Start-Larp-GPU-Profile.bat:7 | Richiama il launcher normale | Start-Larp.bat | Avvio diretto di larp.exe |
| launcher/Start-Larp.bat:3 | Apre Windows PowerShell 5.1 senza profilo, con STA | Start-Larp.ps1 | Sostituito dal processo nativo |
| launcher/Start-Larp.ps1 | Salva configurazione, valida cartelle e prepara Agility/FSR | %APPDATA%/LarpLauncher/settings.json e DLL runtime | Percorsi e controlli mostrati nella GUI |
| launcher/Start-Larp.ps1 | Imposta le cartelle e il comportamento DirectStorage | LARP_GAME_DIR, LARP_CACHE_DIR, LARP_DATA_DIR, LARP_PIPELINE_CACHE_DIR, LARP_DSTORAGE_ORDERING | LaunchPlan nel core |
| launcher/Start-Larp.ps1 | Seleziona input e prompt | LARP_CONTROLS, LARP_PROMPTS | Impostazioni del launcher |
| launcher/Start-Larp.ps1 | Avvia il gioco | larp.exe run "<game>" --console series-s/series-x --execute | Avvio diretto con std::process::Command |
| launcher/Start-Larp.ps1 | Avvia il preload offline | larp.exe preload | Non incluso nella prima anteprima del launcher |
| launcher/Start-Larp.ps1 | Cattura stdout/stderr e controlla il codice di uscita | bin/logs/log-*.log e bin/logs/larp-console-*.log | Log e stato processo nella GUI |

## Parte NVIDIA

Start-Larp-GPU-Profile.bat **non** esegue il comando nv-profile e non cambia la GPU
selezionata dal sistema. Imposta i tre override diagnostici indicati sopra e
richiama il launcher normale.

Il profilo shader heap NVIDIA è un comando separato di larp.exe
(nv-profile --mb 1024/2048) documentato in docs/environment-variables.md e nei
launcher legacy. È intenzionalmente escluso dalla prima versione del launcher
nativo: non viene mostrato, eseguito o elevato.

## Causa verificata del problema della risoluzione

Il launcher PowerShell assegna LARP_RESOLUTION durante ogni avvio. In
crates/larp-hle/src/settings.rs, la funzione env() legge prima
LARP_NATIVE_OUTPUT, poi LARP_NATIVE_SIZE e infine LARP_RESOLUTION; un valore
d'ambiente valido prevale sul valore di settings.ini.

Il parser di crates/larp-hle/src/settings.rs usa parse_env_value() e
crates/larp-game/src/settings.rs definisce per la voce resolution sette scelte:
3840x2160, 5120x1440, 3440x1440, 2560x1440, 1920x1080, 1664x936 e 1280x720.
Il launcher PowerShell accettava dimensioni aggiuntive, ma il parser runtime
non le riconosce e le ignora. Il risultato poteva essere una risoluzione
diversa da quella mostrata nel launcher.

La nuova pagina Grafica:
- legge/scrive il settings.ini nella cartella dati del TitleId;
- usa direttamente la tabella SETTINGS di larp-game per popolare le scelte;
- aggiorna la voce resolution senza cancellare commenti o altre opzioni;
- salva una copia settings.ini.launcher-backup prima della prima modifica;
- non imposta LARP_RESOLUTION, LARP_NATIVE_OUTPUT o LARP_NATIVE_SIZE;
- rilegge settings.ini, così le modifiche apportate dal menu F10 rimangono
  la fonte effettiva.

Non sono offerte risoluzioni arbitrarie finché il runtime LARP non le supporta
esplicitamente. Questa è una limitazione intenzionale, non un fallback silenzioso.

## Loader delle mod

apps/larp/src/mods.rs cerca, nell'ordine:
1. <cartella padre di bin>/mods;
2. <cartella di larp.exe>/mods;
3. %LOCALAPPDATA%/larp/mods.

Accetta soltanto file con estensione DLL o ASI. Ordina i nomi all'interno di
ogni cartella e deduplica i nomi file senza distinzione tra maiuscole e
minuscole: la prima cartella con un nome attivo prevale.

Il loader non carica prima tutte le DLL e poi tutte le ASI: usa l'ordine
lessicografico in ciascuna cartella, poi passa alla cartella successiva.
LARP_NO_MODS=1 disattiva tutto il caricamento. Un errore o un successo viene
riportato nel log tramite tracing::warn!/info! e una riga di console.

Il suffisso .off disattiva un file perché la sua estensione diventa off, quindi
non supera il filtro DLL/ASI del loader. La nuova pagina Mod usa esattamente
questo meccanismo e mostra quale copia prevale in caso di duplicati. In questa
fase non installa archivi e non risolve dipendenze PE.

## Codici di uscita

Il launcher nativo conserva il codice restituito dal processo e lo mostra
nello stato. La diagnosi dettagliata dei codici, il ripristino automatico della
risoluzione e il pacchetto zip guidato restano fasi successive.
