//! rexmate: hot-seat chess where every square is its own Rex pane.
//!
//! `rexmate`        launcher: starts the hub, builds the 8x8 tab with one Rex API call, exits.
//! `rexmate hub S`  owns the game (shakmaty), talks to the squares over Unix socket S.
//! `rexmate sq N S` one square pane: paints its square, reports clicks and keys.

use shakmaty::{Chess, Move, Position, Role, Square};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

type Rgb = (u8, u8, u8);
// light, dark, last-move light, last-move dark, selected, king in check, capture-target light, capture-target dark
const BG: [Rgb; 8] = [
    (240, 217, 181),
    (181, 136, 99),
    (205, 210, 106),
    (170, 162, 58),
    (246, 196, 84),
    (226, 88, 76),
    (176, 206, 130),
    (130, 165, 85),
];
// cburnett pieces by Colin M.L. Burnett (GPLv2+, via lichess), drawn at each pane's pixel size.
const PIECES: [(char, &str); 12] = [
    ('K', include_str!("../pieces/wK.svg")),
    ('Q', include_str!("../pieces/wQ.svg")),
    ('R', include_str!("../pieces/wR.svg")),
    ('B', include_str!("../pieces/wB.svg")),
    ('N', include_str!("../pieces/wN.svg")),
    ('P', include_str!("../pieces/wP.svg")),
    ('k', include_str!("../pieces/bK.svg")),
    ('q', include_str!("../pieces/bQ.svg")),
    ('r', include_str!("../pieces/bR.svg")),
    ('b', include_str!("../pieces/bB.svg")),
    ('n', include_str!("../pieces/bN.svg")),
    ('p', include_str!("../pieces/bP.svg")),
];

fn main() {
    let a: Vec<String> = env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("sq") if a.len() > 3 => square(a[2].parse().unwrap_or(0), &a[3]),
        Some("hub") if a.len() > 2 => hub(&a[2]),
        _ => launch(),
    }
}

fn die(msg: &str) -> ! {
    eprintln!("rexmate: {msg}");
    std::process::exit(1)
}

fn js(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn connect(sock: &str) -> Option<UnixStream> {
    (0..500).find_map(|_| {
        UnixStream::connect(sock).ok().or_else(|| {
            thread::sleep(Duration::from_millis(10));
            None
        })
    })
}

// ------------------------------------------------------------------ launcher

#[allow(clippy::zombie_processes)] // the hub is detached on purpose and outlives the launcher
fn launch() {
    let block = env::var("REX_BLOCK").unwrap_or_else(|_| die("run me inside Rex: the board is made of Rex panes"));
    let exe = env::current_exe().unwrap_or_else(|_| die("can't find my own path"));
    let exe = exe.to_str().unwrap_or_else(|| die("path isn't UTF-8"));
    let sock = env::temp_dir().join(format!("rexmate-{}.sock", std::process::id()));
    let sock = sock
        .to_str()
        .unwrap_or_else(|| die("temp path isn't UTF-8"))
        .to_string();

    // Hub first, detached, so the squares find its socket the moment they start.
    let mut hub = Command::new(exe);
    hub.args(["hub", &sock])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        hub.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    hub.spawn().unwrap_or_else(|e| die(&format!("can't start hub: {e}")));

    // One terminal block per square, no shell in between: [exe, "sq", N, sock].
    let term = |p: usize| {
        format!(
            r#"{{"block":{{"flavor":"com.superlogical.terminal.shell","label":"{}","options":{{"shell":"none","login":false,"command":[{},"sq","{p}",{}]}}}}}}"#,
            sq_of(p),
            js(exe),
            js(&sock)
        )
    };
    fn split(dir: &str, n: &[String]) -> String {
        if n.len() == 1 {
            return n[0].clone();
        }
        let (a, b) = n.split_at(n.len() / 2);
        format!(
            r#"{{"split":{{"direction":"{dir}","before":{},"after":{}}}}}"#,
            split(dir, a),
            split(dir, b)
        )
    }
    let rows: Vec<String> = (0..8)
        .map(|r| split("horizontal", &(0..8).map(|c| term(r * 8 + c)).collect::<Vec<_>>()))
        .collect();
    // No window_label: an explicit tab name would hide the squares' terminal title (the moves) in the tab bar.
    let req = format!(r#"{{"layout":{}}}"#, split("vertical", &rows));

    let mut rex = Command::new("rex")
        .args(["api", "call", "-s", &block, "session.new_window", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| die(&format!("can't run rex: {e}")));
    rex.stdin.take().unwrap().write_all(req.as_bytes()).ok();
    let out = rex.wait_with_output().unwrap_or_else(|e| die(&e.to_string()));
    if !out.status.success() {
        die(String::from_utf8_lossy(&out.stderr).trim()); // the hub exits by itself when no squares arrive
    }
}

// ------------------------------------------------------------------ game (hub side)

/// Pane index (row-major from the top-left) -> square, White at the bottom.
fn sq_of(p: usize) -> Square {
    Square::new(((7 - p / 8) * 8 + p % 8) as u32)
}

/// Where a move lands on screen. shakmaty encodes castling as king-takes-rook; show g/c-file instead.
fn dest(m: &Move) -> Square {
    match *m {
        Move::Castle { king, rook } => Square::new(king as u32 / 8 * 8 + if rook > king { 6 } else { 2 }),
        _ => m.to(),
    }
}

type History = Vec<(Chess, Move, String)>; // position before, move, its SAN

struct Game {
    pos: Chess,
    hist: History,
    prev: Vec<(Chess, History)>, // games replaced by `n`, so `u` can bring them back
    sel: Option<Square>,
    targets: Vec<(Square, Move)>,
}

impl Game {
    fn new() -> Self {
        Game {
            pos: Chess::default(),
            hist: vec![],
            prev: vec![],
            sel: None,
            targets: vec![],
        }
    }

    fn deselect(&mut self) {
        self.sel = None;
        self.targets.clear();
    }

    fn select(&mut self, sq: Square) {
        self.sel = Some(sq);
        self.targets = self
            .pos
            .legal_moves()
            .into_iter()
            .filter(|m| m.from() == Some(sq) && matches!(m.promotion(), None | Some(Role::Queen))) // mouse promotes to queen
            .map(|m| (dest(&m), m))
            .collect();
    }

    fn target(&self, sq: Square) -> Option<Move> {
        self.targets.iter().find(|(s, _)| *s == sq).map(|(_, m)| *m)
    }

    fn play(&mut self, m: Move) {
        let san = shakmaty::san::SanPlus::from_move(self.pos.clone(), m).to_string();
        self.hist.push((self.pos.clone(), m, san));
        self.pos.play_unchecked(m);
        self.deselect();
    }

    /// Takes back a move; at the start of a game, brings back the game `n` replaced.
    fn undo(&mut self) {
        self.deselect();
        if let Some((p, _, _)) = self.hist.pop() {
            self.pos = p;
        } else if let Some((p, h)) = self.prev.pop() {
            (self.pos, self.hist) = (p, h);
        }
    }

    /// New game straight away, no question: `u` brings the old one back.
    fn new_game(&mut self) {
        self.deselect();
        if self.hist.is_empty() {
            return;
        }
        let old = (std::mem::take(&mut self.pos), std::mem::take(&mut self.hist));
        self.prev.push(old);
    }

    fn over(&self) -> bool {
        self.pos.is_checkmate() || self.pos.is_stalemate() || self.pos.is_insufficient_material()
    }

    /// A click on a square: move there if it's a target, else select your own piece (a second
    /// click on it deselects), else deselect.
    fn click(&mut self, pane: usize) {
        if self.over() {
            return;
        } // final position: only u / n do anything
        let sq = sq_of(pane);
        if let Some(m) = self.target(sq) {
            self.play(m);
        } else if self.sel != Some(sq)
            && self
                .pos
                .board()
                .piece_at(sq)
                .is_some_and(|pc| pc.color == self.pos.turn())
        {
            self.select(sq);
        } else {
            self.deselect();
        }
    }

    fn key(&mut self, k: u8) {
        match k {
            b'u' => self.undo(),
            b'n' => self.new_game(),
            27 => self.deselect(), // Esc
            _ => {}
        }
    }

    fn handle(&mut self, pane: usize, msg: &str) {
        let mut it = msg.split(' ');
        match it.next() {
            Some("c") => self.click(pane),
            Some("k") => {
                let hex = it.next().unwrap_or("");
                for i in 0..hex.len() / 2 {
                    if let Ok(b) = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16) {
                        self.key(b);
                    }
                }
            }
            _ => {}
        }
    }

    /// One square's look: "<bg index> <piece FEN char or .> <target dot 0/1> <upside down 0/1>".
    fn view(&self, p: usize) -> String {
        let sq = sq_of(p);
        let light = (sq as u32 % 8 + sq as u32 / 8) % 2 == 1;
        let mut bg = if light { 0 } else { 1 };
        if self
            .hist
            .last()
            .is_some_and(|(_, m, _)| m.from() == Some(sq) || dest(m) == sq)
        {
            bg += 2;
        }
        if self.sel == Some(sq) {
            bg = 4;
        }
        if self.pos.is_check() && self.pos.board().king_of(self.pos.turn()) == Some(sq) {
            bg = 5;
        }
        let pc = self.pos.board().piece_at(sq).map_or('.', |pc| pc.char());
        let target = self.targets.iter().any(|(s, _)| *s == sq);
        if target && pc != '.' {
            bg = if light { 6 } else { 7 };
        } // capture: tint the square (a dot would hide under the piece)
        let toppled = self.pos.is_checkmate() && self.pos.board().king_of(self.pos.turn()) == Some(sq);
        format!("{bg} {pc} {} {}", (target && pc == '.') as u8, toppled as u8)
    }

    /// Short on purpose (Rex truncates tab titles): "rexmate │ 1. e4", "rexmate │ Qxf7#" (SAN marks
    /// check/mate), "rexmate │ ½–½" for a draw, just "rexmate" before the first move.
    fn title(&self) -> String {
        let p = &self.pos;
        let ply = self.hist.len();
        match self.hist.last() {
            None => "rexmate".into(),
            Some(_) if p.is_stalemate() || p.is_insufficient_material() => "rexmate │ ½–½".into(),
            Some((_, _, san)) if p.is_checkmate() => format!("rexmate │ {san}"),
            Some((_, _, san)) => format!(
                "rexmate │ {}{} {san}",
                ply.div_ceil(2),
                if ply % 2 == 1 { "." } else { "…" }
            ),
        }
    }
}

// ------------------------------------------------------------------ hub

enum Ev {
    Join(usize, UnixStream),
    Msg(usize, String),
    Gone(usize),
}

fn hub(sock: &str) {
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).unwrap_or_else(|e| die(&e.to_string()));
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let tx = tx.clone();
            thread::spawn(move || {
                let Ok(reader) = conn.try_clone() else { return };
                let mut lines = BufReader::new(reader).lines().map_while(Result::ok);
                let first = lines.next().unwrap_or_default();
                let Some(p) = first
                    .strip_prefix("hi ")
                    .and_then(|p| p.parse::<usize>().ok())
                    .filter(|p| *p < 64)
                else {
                    return;
                };
                tx.send(Ev::Join(p, conn)).ok();
                for l in lines {
                    tx.send(Ev::Msg(p, l)).ok();
                }
                tx.send(Ev::Gone(p)).ok();
            });
        }
    });

    let mut g = Game::new();
    let mut panes: Vec<Option<UnixStream>> = (0..64).map(|_| None).collect();
    let (mut sent, mut titles) = (vec![String::new(); 64], vec![String::new(); 64]);
    let (mut seen, start) = (false, Instant::now());
    loop {
        let ev = if seen {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(Duration::from_secs(1))
        };
        match ev {
            Ok(Ev::Join(p, s)) => {
                panes[p] = Some(s);
                (sent[p], titles[p]) = (String::new(), String::new());
                seen = true;
            }
            Ok(Ev::Gone(p)) => panes[p] = None,
            Ok(Ev::Msg(p, m)) => g.handle(p, &m),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if (seen && panes.iter().all(Option::is_none)) || (!seen && start.elapsed() > Duration::from_secs(10)) {
            break; // tab closed, or it never came up
        }
        // Each square gets its view, and the title: Rex's tab bar shows the focused pane's title.
        let title = g.title();
        for (p, slot) in panes.iter_mut().enumerate() {
            let v = g.view(p);
            let Some(s) = slot else { continue };
            let mut ok = true;
            if v != sent[p] {
                ok &= writeln!(s, "{v}").is_ok();
                sent[p] = v;
            }
            if title != titles[p] {
                ok &= writeln!(s, "t {title}").is_ok();
                titles[p] = title.clone();
            }
            if !ok {
                *slot = None;
            }
        }
    }
    for s in panes.iter_mut().flatten() {
        writeln!(s, "q").ok();
    }
    let _ = fs::remove_file(sock);
}

// ------------------------------------------------------------------ square pane

/// (columns, rows, cell width px, cell height px) of this pane.
fn winsize() -> (usize, usize, usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) };
    let (c, r) = ((ws.ws_col as usize).max(1), (ws.ws_row as usize).max(1));
    let (cw, ch) = (ws.ws_xpixel as usize / c, ws.ws_ypixel as usize / r);
    if cw == 0 || ch == 0 {
        (c, r, 8, 16)
    } else {
        (c, r, cw, ch)
    }
}

fn b64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() {
                A[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    s
}

fn piece_tree(pc: char) -> Option<resvg::usvg::Tree> {
    let svg = PIECES.iter().find(|(c, _)| *c == pc)?.1;
    resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).ok()
}

/// Union of all pieces' drawn bounds (x, y, w, h in SVG units). Cropping to it, instead of the
/// padded 45x45 viewBox, lets pieces nearly fill the pane while keeping their relative sizes.
fn piece_bounds() -> (f32, f32, f32, f32) {
    static B: std::sync::OnceLock<(f32, f32, f32, f32)> = std::sync::OnceLock::new();
    *B.get_or_init(|| {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for t in PIECES.iter().filter_map(|(c, _)| piece_tree(*c)) {
            let Some(r) = t.root().abs_stroke_bounding_box() else {
                continue;
            };
            (x0, y0, x1, y1) = (x0.min(r.left()), y0.min(r.top()), x1.max(r.right()), y1.max(r.bottom()));
        }
        if x0 < x1 {
            (x0, y0, x1 - x0, y1 - y0)
        } else {
            (0.0, 0.0, 45.0, 45.0)
        }
    })
}

/// The piece as straight-alpha RGBA, as big as fits in pw x ph pixels. Upside down for a mated king.
fn piece_rgba(pc: char, pw: usize, ph: usize, down: bool) -> Option<(Vec<u8>, u32, u32)> {
    let tree = piece_tree(pc)?;
    let (bx, by, bw, bh) = piece_bounds();
    let k = (pw as f32 * 0.98 / bw).min(ph as f32 * 0.97 / bh);
    let (w, h) = ((bw * k).ceil() as u32, (bh * k).ceil() as u32);
    let mut pm = resvg::tiny_skia::Pixmap::new(w, h)?;
    let t = if down {
        resvg::tiny_skia::Transform::from_row(-k, 0.0, 0.0, -k, bx * k + w as f32, by * k + h as f32)
    } else {
        resvg::tiny_skia::Transform::from_row(k, 0.0, 0.0, k, -bx * k, -by * k)
    };
    resvg::render(&tree, t, &mut pm.as_mut());
    Some((straight_rgba(&pm), w, h))
}

/// What the hub says one square should show (see `Game::view`).
struct View {
    bg: usize,
    pc: char,
    dot: bool,
    down: bool,
}

impl View {
    fn parse(l: &str) -> Option<View> {
        let f: Vec<&str> = l.split(' ').collect();
        (f.len() == 4).then(|| View {
            bg: f[0].parse().unwrap_or(0),
            pc: f[1].chars().next().unwrap_or('.'),
            dot: f[2] == "1",
            down: f[3] == "1",
        })
    }
}

/// A legal-move dot: a smooth translucent circle, about a third of the square.
fn dot_rgba(pw: usize, ph: usize) -> Option<(Vec<u8>, u32, u32)> {
    use resvg::tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform};
    let d = (pw.min(ph) as f32 * 0.32).max(4.0);
    let s = d.ceil() as u32;
    let mut pm = Pixmap::new(s, s)?;
    let mut paint = Paint::default();
    paint.set_color_rgba8(20, 85, 30, 120);
    paint.anti_alias = true;
    let circle = PathBuilder::from_circle(d / 2.0, d / 2.0, d / 2.0)?;
    pm.fill_path(&circle, &paint, FillRule::Winding, Transform::identity(), None);
    Some((straight_rgba(&pm), s, s))
}

/// Pixmap pixels as straight (not premultiplied) RGBA, which the Kitty protocol expects.
fn straight_rgba(pm: &resvg::tiny_skia::Pixmap) -> Vec<u8> {
    pm.pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect()
}

/// Paint the pane: the square colour as terminal cells, then the piece (or a legal-move dot) as a
/// Kitty-graphics image at the pane's real pixel size, centred on top.
fn paint(st: &Option<View>) {
    let Some(v) = st else { return };
    let (cols, rows, cw, ch) = winsize();
    let (r, g, b) = BG[v.bg.min(BG.len() - 1)];
    let mut o = format!("\x1b_Ga=d,d=A,q=2\x1b\\\x1b[0m\x1b[48;2;{r};{g};{b}m"); // drop the previous image
    for row in 0..rows {
        o.push_str(&format!("\x1b[{};1H{}", row + 1, " ".repeat(cols)));
    }
    let (pw, ph) = (cols * cw, rows * ch);
    let image = match (v.pc, v.dot) {
        _ if pw.min(ph) < 8 => None,
        ('.', true) => dot_rgba(pw, ph),
        ('.', false) => None,
        (pc, _) => piece_rgba(pc, pw, ph, v.down),
    };
    if let Some((rgba, iw, ih)) = image {
        let (left, top) = ((pw - iw as usize) / 2, (ph - ih as usize) / 2);
        o.push_str(&format!("\x1b[{};{}H", top / ch + 1, left / cw + 1));
        let data = b64(&rgba);
        let chunks: Vec<&str> = data
            .as_bytes()
            .chunks(4096)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let more = (i + 1 < chunks.len()) as u8;
            if i == 0 {
                o.push_str(&format!(
                    "\x1b_Ga=T,f=32,s={iw},v={ih},X={},Y={},C=1,q=2,m={more};{chunk}\x1b\\",
                    left % cw,
                    top % ch
                ));
            } else {
                o.push_str(&format!("\x1b_Gm={more};{chunk}\x1b\\"));
            }
        }
    }
    let mut out = std::io::stdout().lock();
    out.write_all(o.as_bytes()).ok();
    out.flush().ok();
}

fn restore(orig: &libc::termios) {
    print!("\x1b[?1004l\x1b[?1000l\x1b[?1006l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
    std::io::stdout().flush().ok();
    unsafe { libc::tcsetattr(0, libc::TCSANOW, orig) };
}

fn square(pane: usize, sock: &str) {
    let Some(mut s) = connect(sock) else { return };
    writeln!(s, "hi {pane}").ok();

    // SIGWINCH is handled by a thread that sigwaits on it, so block it everywhere first.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    unsafe {
        // macOS discards default-ignored signals like SIGWINCH unless a handler exists, even for sigwait
        extern "C" fn noop(_: libc::c_int) {}
        libc::signal(libc::SIGWINCH, noop as *const () as libc::sighandler_t);
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGWINCH);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        libc::tcgetattr(0, &mut orig);
        let mut raw = orig;
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSANOW, &raw);
    }
    print!("\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[?1000h\x1b[?1006h\x1b[?1004h"); // 1000+1006: clicks, 1004: focus in/out
    std::io::stdout().flush().ok();

    let state = Arc::new(Mutex::new(None::<View>));
    let st = state.clone();
    let reader = s.try_clone().unwrap_or_else(|_| std::process::exit(1));
    thread::spawn(move || {
        // hub -> paint
        for l in BufReader::new(reader).lines().map_while(Result::ok) {
            if l == "q" {
                break;
            }
            if let Some(t) = l.strip_prefix("t ") {
                print!("\x1b]2;{t}\x07"); // terminal title: what the tab bar shows
                std::io::stdout().flush().ok();
                continue;
            }
            if let Some(v) = View::parse(&l) {
                let mut g = st.lock().unwrap();
                *g = Some(v);
                paint(&g);
            }
        }
        restore(&orig);
        std::process::exit(0);
    });
    let st = state.clone();
    thread::spawn(move || {
        loop {
            // resize -> repaint
            let mut sig = 0;
            unsafe { libc::sigwait(&set, &mut sig) };
            paint(&st.lock().unwrap());
        }
    });

    // stdin -> hub: a left-button press (SGR mouse report ESC [ < 0 ; x ; y M) is a click, the rest is keys.
    // Rex may spend the first click on an unfocused pane just focusing it. So a focus-in report
    // (ESC [ I) with no press right behind it counts as a click on this square.
    let mut buf = [0u8; 1024];
    let mut focus_click = false;
    loop {
        if focus_click {
            let mut pfd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pfd, 1, 120) } == 0 {
                writeln!(s, "c").ok();
                focus_click = false;
                continue;
            }
        }
        let n = match std::io::stdin().read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let (d, mut i, mut keys) = (&buf[..n], 0, String::new());
        while i < n {
            if d[i..].starts_with(b"\x1b[I") || d[i..].starts_with(b"\x1b[O") {
                focus_click |= d[i + 2] == b'I';
                i += 3;
            } else if d[i..].starts_with(b"\x1b[<") {
                let Some(end) = d[i..].iter().position(|&c| c == b'M' || c == b'm').map(|e| i + e) else {
                    break;
                };
                if d[i + 3..end].starts_with(b"0;") && d[end] == b'M' {
                    focus_click = false; // the click came through after all
                    writeln!(s, "c").ok();
                }
                i = end + 1;
            } else {
                keys.push_str(&format!("{:02x}", d[i]));
                i += 1;
            }
        }
        if !keys.is_empty() {
            writeln!(s, "k {keys}").ok();
        }
    }
    restore(&orig);
}

#[cfg(test)]
mod tests {
    use super::*;
    use shakmaty::Color;

    fn pane(sq: Square) -> usize {
        (0..64).find(|&p| sq_of(p) == sq).unwrap()
    }

    fn play(g: &mut Game, moves: &[(Square, Square)]) {
        for &(a, b) in moves {
            g.click(pane(a));
            g.click(pane(b));
        }
    }

    const SCHOLARS: [(Square, Square); 7] = [
        (Square::E2, Square::E4),
        (Square::E7, Square::E5),
        (Square::F1, Square::C4),
        (Square::B8, Square::C6),
        (Square::D1, Square::H5),
        (Square::G8, Square::F6),
        (Square::H5, Square::F7),
    ];

    #[test]
    fn mapping() {
        assert_eq!(sq_of(0), Square::A8);
        assert_eq!(sq_of(56), Square::A1);
        assert_eq!(sq_of(63), Square::H1);
    }

    #[test]
    fn click_select_move_undo_castle() {
        let mut g = Game::new();
        g.click(pane(Square::E2));
        assert_eq!(g.targets.len(), 2);
        g.click(pane(Square::E4));
        assert_eq!(g.pos.turn(), Color::Black);
        g.click(pane(Square::B8));
        g.click(pane(Square::B8)); // second click on the selected piece deselects
        assert!(g.sel.is_none());
        g.click(pane(Square::B8));
        g.click(pane(Square::G8)); // another own piece: select that instead
        assert_eq!(g.sel, Some(Square::G8));
        play(
            &mut g,
            &[
                (Square::E7, Square::E5),
                (Square::G1, Square::F3),
                (Square::B8, Square::C6),
                (Square::F1, Square::C4),
                (Square::G8, Square::F6),
                (Square::E1, Square::G1),
            ],
        );
        assert_eq!(g.pos.board().piece_at(Square::G1).map(|p| p.role), Some(Role::King)); // castled via g1
        assert!(g.view(pane(Square::G1)).starts_with('2') || g.view(pane(Square::G1)).starts_with('3'));
        g.handle(0, "k 75"); // u
        assert_eq!(g.pos.board().piece_at(Square::E1).map(|p| p.role), Some(Role::King));
        g.click(pane(Square::E2));
        g.click(pane(Square::A6)); // illegal target: just deselects
        assert!(g.sel.is_none());
        g.handle(pane(Square::D2), "c"); // the message a square sends
        assert_eq!(g.sel, Some(Square::D2));
    }

    #[test]
    fn new_game_is_undoable() {
        let mut g = Game::new();
        play(&mut g, &SCHOLARS[..3]);
        g.handle(0, "k 6e"); // n: new game at once
        assert!(g.hist.is_empty() && g.pos == Chess::default());
        assert_eq!(g.title(), "rexmate");
        g.handle(0, "k 75"); // u: the old game is back
        assert_eq!(g.hist.len(), 3);
        g.key(b'n');
        g.key(b'n'); // a second n on an empty board doesn't stack an empty game
        assert_eq!(g.prev.len(), 1);
    }

    #[test]
    fn scholars_mate() {
        let mut g = Game::new();
        play(&mut g, &SCHOLARS);
        assert_eq!(g.title(), "rexmate │ Qxf7#");
        assert_eq!(g.view(pane(Square::E8)), "5 k 0 1"); // red square, toppled king
        g.click(pane(Square::A2)); // game over: clicks do nothing
        assert!(g.sel.is_none());
        g.key(b'u');
        assert!(!g.over());
        assert_eq!(g.title(), "rexmate │ 3… Nf6");
    }
}
