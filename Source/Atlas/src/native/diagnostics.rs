use std::{collections::VecDeque, io::{self, Read}, sync::{Arc, Mutex}, thread::{self, JoinHandle}};

pub(super) type Errors = Arc<Mutex<VecDeque<String>>>;

// Only known categories leave this collector. Raw core output may contain
// subscription URLs, passwords, user paths or device IDs and is never retained.
pub(super) fn classify(line: &str) -> Option<&'static str> {
    let line = line.to_ascii_lowercase();
    if !["error","fatal","panic","fail","warn","denied","refused","unreachable","invalid","unauthorized","timeout","timed out","10055","no buffer space"].iter().any(|word|line.contains(word)) {return None;}
    if line.contains("10055") || line.contains("no buffer space") { Some("Ресурсы: Windows не хватает сетевых буферов (10055).") }
    else if line.contains("certificate") || line.contains("x509") { Some("TLS: не удалось проверить сертификат сервера.") }
    else if line.contains("authentication") || line.contains("unauthorized") || line.contains("invalid password") { Some("Авторизация: сервер отклонил учётные данные.") }
    else if line.contains("dns") || line.contains("no such host") || line.contains("name resolution") { Some("DNS: не удалось разрешить имя сервера.") }
    else if line.contains("tun") && (line.contains("denied") || line.contains("failed") || line.contains("error")) { Some("TUN: не удалось создать или настроить интерфейс.") }
    else if line.contains("address already in use") || line.contains("10048") { Some("Локальный порт: адрес уже занят другой программой.") }
    else if line.contains("handshake") || line.contains("tls") { Some("TLS/QUIC: не удалось согласовать защищённое соединение.") }
    else if line.contains("timeout") || line.contains("timed out") { Some("Сеть: сервер не ответил за отведённое время.") }
    else if line.contains("refused") || line.contains("unreachable") { Some("Сеть: соединение отклонено или адрес недоступен.") }
    else if line.contains("unknown field") || line.contains("unknown protocol") || line.contains("unsupported") { Some("Профиль: ядро не поддерживает один из параметров.") }
    else if line.contains("fatal") || line.contains("panic") || line.contains("error") { Some("Ядро сообщило об ошибке без распознанной категории.") }
    else { None }
}

pub(super) fn collect(mut reader: impl Read + Send + 'static, errors: Errors) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name("core-errors".into()).stack_size(128 * 1024).spawn(move || {
        let mut chunk = [0u8; 2048]; let mut line = Vec::with_capacity(2048);
        loop {
            let length = match reader.read(&mut chunk) { Ok(0) | Err(_) => break, Ok(length) => length };
            for byte in &chunk[..length] {
                if *byte == b'\n' { record(&line, &errors); line.clear(); }
                else if line.len() < 2048 { line.push(*byte); }
            }
        }
        record(&line, &errors);
    })
}

fn record(line: &[u8], errors: &Errors) {
    if let Some(message) = classify(&String::from_utf8_lossy(line)) {
        let mut errors = errors.lock().unwrap_or_else(|e| e.into_inner());
        if errors.back().is_some_and(|previous| previous == message) { return; }
        if errors.len() == 16 { errors.pop_front(); }
        errors.push_back(message.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hostile_core_output_is_bounded_and_never_exports_secrets() {
        let errors = Errors::default();
        let secret = "https://user:password@provider.test/sub/private?hwid=secret";
        let mut input = format!("ERROR TLS certificate failed: {secret}\n").into_bytes();
        input.extend(vec![b'x'; 200_000]); input.extend_from_slice(b"\n");
        for _ in 0..100 { input.extend_from_slice(b"DNS failed\nTLS handshake failed\n"); }
        collect(io::Cursor::new(input), errors.clone()).unwrap().join().unwrap();
        let stored = errors.lock().unwrap(); assert_eq!(stored.len(), 16);
        assert!(!stored.iter().any(|message| message.contains("password") || message.contains("provider.test") || message.contains("secret")));
        assert!(classify("x509: invalid certificate").unwrap().contains("TLS"));
        assert!(classify("INFO DNS resolved example.test").is_none());
        assert!(classify("INFO TLS handshake completed").is_none());
    }
}
