use super::*;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const FRAGMENT: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode { Interrupt, Ignore, Reject, WrongRange, Corrupt }

type Requests = Arc<StdMutex<Vec<Option<(usize, usize)>>>>;

async fn serve(socket: TcpStream, data: Arc<Vec<u8>>, requests: Requests, mode: Mode) -> Result<()> {
    let mut stream = BufReader::new(socket);
    let mut range = None;
    loop {
        let mut line = String::new();
        ensure!(stream.read_line(&mut line).await? > 0, "missing request");
        if line == "\r\n" { break; }
        if let Some(value) = line.to_lowercase().trim().strip_prefix("range: bytes=") {
            let (start, end) = value.split_once('-').unwrap();
            range = Some((start.parse::<usize>()?, end.parse::<usize>()?));
        }
    }
    requests.lock().unwrap().push(range);
    let socket = stream.get_mut();
    let total = data.len();
    if mode == Mode::Reject && range.is_some() {
        socket.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n").await?;
        return Ok(());
    }
    let Some((start, end)) = range.filter(|_| mode != Mode::Ignore) else {
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n\r\n").as_bytes()).await?;
        socket.write_all(&data).await?;
        return Ok(());
    };
    let length = end + 1 - start;
    let claimed = if mode == Mode::WrongRange { start + 1 } else { start };
    socket.write_all(format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {claimed}-{end}/{total}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    ).as_bytes()).await?;
    if mode == Mode::WrongRange { return Ok(()); }
    if mode == Mode::Interrupt {
        // No response completes until the full set of requests is in flight.
        while requests.lock().unwrap().len() < CONNECTIONS {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if start == 0 {
            socket.write_all(&data[..FRAGMENT]).await?;
            tokio::time::sleep(Duration::from_millis(60)).await;
            return Ok(());
        }
    }
    if mode == Mode::Corrupt && start == PART {
        socket.write_all(&[data[start] ^ 1]).await?;
        socket.write_all(&data[start + 1..=end]).await?;
    } else {
        socket.write_all(&data[start..=end]).await?;
    }
    Ok(())
}

async fn fixture(mode: Mode) -> (Vec<Option<(usize, usize)>>, Vec<Progress>) {
    let length = if mode == Mode::Interrupt { PART * (CONNECTIONS + 1) + 117 } else { PART + 117 };
    let data = Arc::new((0..length).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let descriptor = Package {
        component: "Desktop", version: "fixture",
        url: Url::parse(&format!("http://{}/file", listener.local_addr().unwrap())).unwrap(),
        bytes: length as u64,
        sha256: Box::leak(format!("{:x}", Sha256::digest(&*data)).into_boxed_str()),
    };
    let requests = Requests::default();
    let log = requests.clone();
    let body = data.clone();
    let server = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            tasks.spawn(serve(socket, body.clone(), log.clone(), mode));
        }
    });
    let events = StdMutex::new(Vec::new());
    let dir = tempfile::tempdir().unwrap();
    // Match the archive creation mode used by the macOS staging path.
    let archive = std::fs::File::create_new(dir.path().join("package")).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(25),
        descriptor.download(archive, &|p| events.lock().unwrap().push(p))).await.unwrap();
    server.abort();
    let _ = server.await;
    let events = events.into_inner().unwrap();
    let valid = !matches!(mode, Mode::WrongRange | Mode::Corrupt);
    assert_eq!(result.is_ok(), valid, "{mode:?} {result:?}");
    assert_eq!(events.iter().filter(|p| p.bytes == p.total).count(), usize::from(valid));
    if let Ok(mut file) = result {
        let mut actual = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut actual).unwrap();
        assert_eq!(actual.len(), data.len());
        assert!(actual == *data);
    }
    let calls = requests.lock().unwrap().clone();
    (calls, events)
}

#[tokio::test]
async fn fifty_parallel_requests_resume_only_the_missing_suffix() {
    assert_eq!(CONNECTIONS, 50);
    let (mut calls, events) = fixture(Mode::Interrupt).await;
    let size = PART * (CONNECTIONS + 1) + 117;
    let mut expected: Vec<_> = (0..size).step_by(PART)
        .map(|start| Some((start, (start + PART).min(size) - 1))).collect();
    expected.push(Some((FRAGMENT, PART - 1)));
    calls.sort();
    expected.sort();
    assert_eq!(calls, expected);
    assert!(events.iter().any(|p| p.phase == "resume" && p.bytes >= FRAGMENT as u64));
    assert!(events.iter().any(|p| p.phase == "verify"));
    let bytes: Vec<_> = events.iter().filter(|p| p.phase == "download").map(|p| p.bytes).collect();
    assert!(bytes[1] < size as u64 / 100);
    assert!(bytes.windows(2).all(|w| w[0] < w[1]));
}

#[tokio::test]
async fn ignored_or_unsupported_ranges_use_one_full_body() {
    let (calls, _) = fixture(Mode::Ignore).await;
    assert_eq!(calls, [Some((0, PART - 1))]);
    let (calls, _) = fixture(Mode::Reject).await;
    assert_eq!(calls, [Some((0, PART - 1)), None]);
}

#[tokio::test]
async fn reject_shifted_ranges_and_corrupted_parts() {
    let (calls, _) = fixture(Mode::WrongRange).await;
    assert_eq!(calls, [Some((0, PART - 1))]);
    fixture(Mode::Corrupt).await;
}
