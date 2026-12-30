//! Dictée hors ligne : micro via PulseAudio, reconnaissance via Vosk (modèle français).
//! Les deux bibliothèques sont chargées à l'exécution : rien à lier à la compilation.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once, OnceLock};
use std::time::Instant;

#[link(name = "dl")]
extern "C" {
    fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
    fn sched_setaffinity(pid: c_int, size: usize, mask: *const u64) -> c_int;
    fn dlerror() -> *const c_char;
    fn dlsym(lib: *mut c_void, name: *const c_char) -> *mut c_void;
}

unsafe fn open(path: &CStr) -> Result<*mut c_void, String> {
    let lib = dlopen(path.as_ptr(), 2); // RTLD_NOW
    if lib.is_null() {
        let p = dlerror();
        let why = if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() };
        let full = path.to_string_lossy();
        eprintln!("[DICTEE] chargement de {full} : {why}");
        let name = full.rsplit('/').next().unwrap_or_default();
        return Err(format!("{name} : échec (journal)"));
    }
    Ok(lib)
}

unsafe fn sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Result<T, String> {
    let p = dlsym(lib, name.as_ptr());
    if p.is_null() {
        return Err(format!("symbole absent : {}", name.to_string_lossy()));
    }
    Ok(std::mem::transmute_copy(&p))
}

fn vosk_dir() -> PathBuf {
    std::env::var_os("APP_DIR").map(PathBuf::from).unwrap_or_default().join("vosk")
}

/// Témoin « micro déjà autorisé » (Ubuntu Touch seulement).
fn permission_marker() -> Option<PathBuf> {
    let app = std::env::var("APP_ID").ok()?;
    Some(dirs::data_dir()?.join(app.split('_').next()?).join("micro_ok"))
}

/// Au premier usage, la demande d'autorisation passe par une fenêtre Qt (même confinement,
/// donc même autorisation) : Lomiri ne l'affiche pas par-dessus notre fenêtre Wayland.
fn ask_permission() -> Result<(), String> {
    let Some(marker) = permission_marker() else { return Ok(()) };
    if marker.exists() {
        return Ok(());
    }
    // L'emplacement de qmlscene varie selon les images : on essaie chacun.
    let qml = vosk_dir().with_file_name("micro.qml");
    let started = [
        "/usr/lib/qt5/bin/qmlscene",
        "/usr/bin/qmlscene",
        "/usr/lib/aarch64-linux-gnu/qt5/bin/qmlscene",
        "qmlscene",
    ]
    .iter()
    .any(|bin| {
        match std::process::Command::new(bin).env("QT_SELECT", "qt5").arg(&qml).status() {
            Ok(status) => {
                eprintln!("[DICTEE] {bin} : {status}");
                status.success()
            }
            Err(e) => {
                eprintln!("[DICTEE] {bin} : {e}");
                false
            }
        }
    });
    if !started {
        return Err("Fenêtre micro impossible".into());
    }
    if marker.exists() {
        Ok(())
    } else {
        Err("Micro non autorisé".into())
    }
}

/// Une dictée en cours : enregistrement jusqu'à `stop`, puis transcription.
pub struct Dictation {
    stop: Arc<AtomicBool>,
    open: Arc<AtomicBool>,
    preview: Arc<Mutex<String>>,
    rx: mpsc::Receiver<Result<String, String>>,
}

impl Dictation {
    pub fn start(english: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let flag = stop.clone();
        let preview = Arc::new(Mutex::new(String::new()));
        let live = preview.clone();
        let open = Arc::new(AtomicBool::new(false));
        let ready = open.clone();
        std::thread::spawn(move || {
            // La reconnaissance tourne pendant l'enregistrement : après « Stop », il reste peu à faire.
            let (audio_tx, audio_rx) = mpsc::channel();
            let recognizer = std::thread::spawn(move || recognize(audio_rx, english, &live));
            let recorded = unsafe { record(&flag, &ready, audio_tx, english) };
            let stopped = Instant::now();
            let text = recognizer.join().unwrap_or_else(|_| Err("dictée interrompue".into()));
            eprintln!("[DICTEE] texte prêt {:.1} s après l'arrêt", stopped.elapsed().as_secs_f32());
            let result = recorded.and(text);
            // Le texte dicté n'est pas écrit dans le journal, seulement sa longueur.
            match &result {
                Ok(text) => eprintln!("[DICTEE] transcription : {} caractères", text.chars().count()),
                Err(e) => eprintln!("[DICTEE] erreur : {e}"),
            }
            let _ = tx.send(result);
        });
        Self { stop, open, preview, rx }
    }

    /// Vrai une fois le micro réellement ouvert (après l'éventuelle demande d'autorisation).
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    /// Texte reconnu jusqu'ici, ponctuation comprise.
    pub fn preview(&self) -> String {
        self.preview.lock().map(|p| p.clone()).unwrap_or_default()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn recording(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    pub fn poll(&self) -> Option<Result<String, String>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err("dictée interrompue".into())),
        }
    }
}

impl Drop for Dictation {
    fn drop(&mut self) {
        self.stop();
    }
}

/// PCM 16 bits mono 16 kHz, 60 s au maximum.
unsafe fn record(
    stop: &AtomicBool,
    opened: &AtomicBool,
    audio: mpsc::Sender<Vec<u8>>,
    english: bool,
) -> Result<(), String> {
    if !model_dir(english).is_dir() {
        return Err("Modèle vocal absent".into());
    }
    ask_permission()?;
    #[repr(C)]
    struct Spec {
        format: c_int,
        rate: u32,
        channels: u8,
    }
    type New = unsafe extern "C" fn(
        *const c_char, *const c_char, c_int, *const c_char, *const c_char,
        *const Spec, *const c_void, *const u32, *mut c_int,
    ) -> *mut c_void;
    type Read = unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_int) -> c_int;
    type Free = unsafe extern "C" fn(*mut c_void);
    type StrErr = unsafe extern "C" fn(c_int) -> *const c_char;

    let lib = open(c"libpulse-simple.so.0")?;
    let new: New = sym(lib, c"pa_simple_new")?;
    let read: Read = sym(lib, c"pa_simple_read")?;
    let free: Free = sym(lib, c"pa_simple_free")?;
    let strerror: StrErr = sym(lib, c"pa_strerror")?;

    let spec = Spec { format: 3, rate: 16_000, channels: 1 }; // S16LE
    // pa_buffer_attr : petits fragments (0,1 s) pour ne pas perdre la fin de la phrase.
    let attr = [u32::MAX, u32::MAX, u32::MAX, u32::MAX, 3200u32];
    let mut err = 0;
    let mic = new(
        null(), c"UTmail".as_ptr(), 2, null(), c"dictee".as_ptr(),
        &spec, null(), attr.as_ptr(), &mut err,
    );
    if mic.is_null() {
        // Autorisation retirée depuis : la redemander au prochain essai.
        if let Some(marker) = permission_marker() {
            let _ = std::fs::remove_file(marker);
        }
        // Le code vient en premier : il reste lisible si le message est tronqué.
        let why = CStr::from_ptr(strerror(err)).to_string_lossy().into_owned();
        eprintln!("[DICTEE] pa_simple_new : code {err}, {why}");
        // 8 = délai de 30 s dépassé, typiquement pendant la demande d'autorisation.
        if err == 8 {
            return Err("Autorisez, puis retouchez 🎤".into());
        }
        return Err(format!("Micro ({err}) : {why}"));
    }
    opened.store(true, Ordering::Relaxed);
    let (mut total, mut peak) = (0usize, 0u16);
    let mut chunk = [0u8; 3200];
    while !stop.load(Ordering::Relaxed) && total < 60 * 32_000 {
        if read(mic, chunk.as_mut_ptr().cast(), chunk.len(), &mut err) < 0 {
            eprintln!("[DICTEE] lecture du micro : code {err}");
            break;
        }
        total += chunk.len();
        for b in chunk.chunks_exact(2) {
            peak = peak.max(i16::from_le_bytes([b[0], b[1]]).unsigned_abs());
        }
        if audio.send(chunk.to_vec()).is_err() {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    free(mic);
    eprintln!("[DICTEE] son : {:.1} s, niveau max {peak}/32768", total as f32 / 32_000.0);
    if total > 0 && peak == 0 {
        return Err("Aucun son capté".into());
    }
    Ok(())
}

/// Bibliothèque Vosk, chargée une seule fois.
struct Vosk {
    model_new: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    rec_new: unsafe extern "C" fn(*mut c_void, f32) -> *mut c_void,
    rec_free: unsafe extern "C" fn(*mut c_void),
    accept: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_int,
    result: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    last: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    partial: unsafe extern "C" fn(*mut c_void) -> *const c_char,
}

fn vosk() -> Result<&'static Vosk, String> {
    static VOSK: OnceLock<Result<Vosk, String>> = OnceLock::new();
    VOSK.get_or_init(|| unsafe { load() }).as_ref().map_err(Clone::clone)
}

fn cpath(p: PathBuf) -> Result<CString, String> {
    CString::new(p.into_os_string().into_encoded_bytes()).map_err(|e| e.to_string())
}

fn model_dir(english: bool) -> PathBuf {
    vosk_dir().join(if english { "model-en" } else { "model" })
}

/// Modèle d'une langue (VoskModel*), chargé au premier besoin puis gardé.
fn load_model(english: bool) -> Result<usize, String> {
    static MODELS: [OnceLock<Result<usize, String>>; 2] = [OnceLock::new(), OnceLock::new()];
    MODELS[usize::from(english)]
        .get_or_init(|| {
            let v = vosk()?;
            let start = Instant::now();
            let model = unsafe { (v.model_new)(cpath(model_dir(english))?.as_ptr()) };
            if model.is_null() {
                return Err("Modèle vocal illisible".into());
            }
            eprintln!("[DICTEE] modèle chargé en {:.1} s", start.elapsed().as_secs_f32());
            Ok(model as usize)
        })
        .clone()
}

/// Charge le modèle en arrière-plan avant la première dictée.
pub fn preload(english: bool) {
    static ONCE: [Once; 2] = [Once::new(), Once::new()];
    ONCE[usize::from(english)].call_once(|| {
        std::thread::spawn(move || {
            let _ = load_model(english);
        });
    });
}

unsafe fn load() -> Result<Vosk, String> {
    // libatomic est fournie avec l'application : chargée d'avance, Vosk la trouve.
    let _ = dlopen(cpath(vosk_dir().join("libatomic.so.1"))?.as_ptr(), 2);
    let lib = open(&cpath(vosk_dir().join("libvosk.so"))?)?;
    Ok(Vosk {
        model_new: sym(lib, c"vosk_model_new")?,
        rec_new: sym(lib, c"vosk_recognizer_new")?,
        rec_free: sym(lib, c"vosk_recognizer_free")?,
        accept: sym(lib, c"vosk_recognizer_accept_waveform")?,
        result: sym(lib, c"vosk_recognizer_result")?,
        last: sym(lib, c"vosk_recognizer_final_result")?,
        partial: sym(lib, c"vosk_recognizer_partial_result")?,
    })
}

unsafe fn field(p: *const c_char, key: &str) -> String {
    serde_json::from_slice::<serde_json::Value>(CStr::from_ptr(p).to_bytes())
        .ok()
        .and_then(|v| v[key].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Réserve le fil courant aux cœurs les plus rapides (téléphones big.LITTLE).
fn use_fast_cores() {
    let freqs: Vec<(u32, u64)> = (0..16)
        .filter_map(|i| {
            let path = format!("/sys/devices/system/cpu/cpu{i}/cpufreq/cpuinfo_max_freq");
            Some((i, std::fs::read_to_string(path).ok()?.trim().parse().ok()?))
        })
        .collect();
    let mask: u64 = match freqs.iter().map(|f| f.1).min() {
        Some(slowest) => freqs.iter().filter(|f| f.1 > slowest).fold(0, |m, f| m | 1 << f.0),
        None => 0xF0, // fréquences illisibles : les cœurs 4 à 7 sont d'ordinaire les rapides
    };
    let status = if mask == 0 { -1 } else { unsafe { sched_setaffinity(0, 8, &mask) } };
    eprintln!("[DICTEE] cœurs rapides {mask:#x}, {} fréquences lues, résultat {status}", freqs.len());
}

fn recognize(
    audio: mpsc::Receiver<Vec<u8>>,
    english: bool,
    preview: &Mutex<String>,
) -> Result<String, String> {
    let (v, model) = (vosk()?, load_model(english)?);
    use_fast_cores();
    let add = |done: &mut String, text: String| {
        if !text.is_empty() {
            done.push_str(&text);
            done.push(' ');
        }
    };
    unsafe {
        let rec = (v.rec_new)(model as *mut c_void, 16_000.0);
        if rec.is_null() {
            return Err("Reconnaissance impossible".into());
        }
        let mut done = String::new();
        // La boucle finit quand le micro ferme le canal.
        for (n, chunk) in audio.iter().enumerate() {
            if (v.accept)(rec, chunk.as_ptr().cast(), chunk.len() as c_int) == 1 {
                add(&mut done, field((v.result)(rec), "text"));
            } else if n % 4 == 3 {
                let partial = field((v.partial)(rec), "partial");
                if let Ok(mut shown) = preview.lock() {
                    *shown = punctuate(&format!("{done}{partial}"), english);
                }
            }
        }
        add(&mut done, field((v.last)(rec), "text"));
        (v.rec_free)(rec);
        Ok(punctuate(&done, english))
    }
}

/// Les mots de ponctuation dictés deviennent des signes.
fn punctuate(text: &str, english: bool) -> String {
    const FR: &[(&str, &str)] = &[
        ("point d'interrogation", "?"), ("point d'exclamation", "!"), ("points de suspension", "…"),
        ("point virgule", ";"), ("point-virgule", ";"), ("deux points", ":"),
        ("nouveau paragraphe", "\n\n"), ("à la ligne", "\n"), ("a la ligne", "\n"),
        ("ouvrez les guillemets", "«"), ("fermez les guillemets", "»"),
        ("virgule", ","), ("point", "."),
    ];
    const EN: &[(&str, &str)] = &[
        ("question mark", "?"), ("exclamation mark", "!"), ("exclamation point", "!"),
        ("semi colon", ";"), ("semicolon", ";"), ("colon", ":"),
        ("new paragraph", "\n\n"), ("new line", "\n"), ("newline", "\n"),
        ("open quotes", "“"), ("close quotes", "”"), ("ellipsis", "…"),
        ("comma", ","), ("full stop", "."), ("period", "."),
    ];
    // Après ces mots, « point » ou « period » est un nom : « un point », « the period ».
    let (marks, nouns, after): (_, &[&str], _) = if english {
        (EN, &["a", "the", "this", "that", "trial", "time", "grace", "same", "each"], "of")
    } else {
        (FR, &["un", "le", "ce", "au", "du", "quel", "mon", "son", "votre", "notre", "les", "ces", "des", "aucun"], "de")
    };
    let text = text.replace('’', "'").replace("' ", "'");
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut out = String::new();
    let mut capital = true;
    let mut i = 0;
    'words: while i < words.len() {
        let prev = if i > 0 { words[i - 1] } else { "" };
        let next = words.get(i + 1).copied().unwrap_or("");
        for &(spoken, mark) in marks {
            let len = spoken.split(' ').count();
            if i + len > words.len() || !spoken.split(' ').eq(words[i..i + len].iter().copied()) {
                continue;
            }
            if matches!(spoken, "point" | "deux points" | "period") && (nouns.contains(&prev) || next == after) {
                continue;
            }
            let inline = !out.is_empty() && !out.ends_with('\n');
            // Espace avant les signes doubles : règle française seulement.
            if inline && !english && matches!(mark, "?" | "!" | ":" | ";" | "»") {
                out.push('\u{a0}');
            }
            if inline && matches!(mark, "«" | "“") {
                out.push(' ');
            }
            out.push_str(mark);
            if mark == "«" {
                out.push('\u{a0}');
            }
            capital |= matches!(mark, "." | "?" | "!" | "\n" | "\n\n");
            i += len;
            continue 'words;
        }
        if !out.is_empty() && !out.ends_with(['\n', '\u{a0}', '“']) {
            out.push(' ');
        }
        let pronoun = english && (words[i] == "i" || words[i].starts_with("i'"));
        let mut chars = words[i].chars();
        if capital || pronoun {
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
            }
        }
        out.push_str(chars.as_str());
        capital = false;
        i += 1;
    }
    out
}
