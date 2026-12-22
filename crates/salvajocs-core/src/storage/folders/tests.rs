use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::time::Duration;

use super::*;
use crate::storage::{CleanupStep, CleanupTask, Monitor, RepoLocation};

/// The packs the server holds, each in the folder its name starts with.
const PACKS: [(&str, u32); 3] = [("00", 10), ("3f", 20), ("ff", 30)];

fn name(folder: &str) -> String {
    folder.repeat(32)
}

/// What a WebDAV server was asked.
#[derive(Default)]
struct Asked {
    folders: Vec<String>,
    /// How many requests are being answered now, and the most there were at once.
    now: usize,
    most: usize,
}

/// A WebDAV server that lists only one folder per request, as Nextcloud does, and holds
/// [`PACKS`] below `/dav/repo/`. Returns its URL and what it was asked.
fn server() -> (String, Arc<Mutex<Asked>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/dav", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Asked::default()));
    let shared = asked.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let asked = shared.clone();
            thread::spawn(move || answer(stream, &asked));
        }
    });
    (url, asked)
}

fn answer(mut stream: TcpStream, asked: &Mutex<Asked>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let (mut head, mut length) = (String::new(), 0);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) <= 2 {
            break;
        }
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        head += &line;
    }
    reader.read_exact(&mut vec![0; length]).unwrap();
    let path = head.split(' ').nth(1).unwrap().to_owned();
    {
        let mut asked = asked.lock().unwrap();
        asked.folders.push(path.clone());
        asked.now += 1;
        asked.most = asked.most.max(asked.now);
    }
    thread::sleep(Duration::from_millis(5));

    let entry = |href: &str, kind: &str, size: u32| {
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
             <d:resourcetype>{kind}</d:resourcetype>\
             <d:getcontentlength>{size}</d:getcontentlength>\
             <d:getlastmodified>Tue, 22 Dec 2026 10:00:00 GMT</d:getlastmodified>\
             </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )
    };
    let mut body = entry(&path, "<d:collection/>", 0);
    for (folder, size) in PACKS {
        if path == format!("/dav/repo/data/{folder}/") {
            body += &entry(&format!("{path}{}", name(folder)), "", size);
            body += &entry(&format!("{path}not-a-pack"), "", 5);
        }
    }
    let body =
        format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">{body}</d:multistatus>");
    asked.lock().unwrap().now -= 1;
    let _ = write!(
        stream,
        "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

fn webdav(url: String, options: &[(&str, &str)]) -> RepoLocation {
    let mut location = RepoLocation::new("opendal:webdav".to_owned(), BTreeMap::new());
    location.options.insert("endpoint".to_owned(), url);
    location.options.insert("root".to_owned(), "/repo/".into());
    for (key, value) in options {
        (location.options).insert((*key).to_owned(), (*value).to_owned());
    }
    location
}

/// Lists the packs at `location`, sorted.
fn packs(location: &RepoLocation, watch: &Watch) -> Vec<(Id, u32)> {
    let (backends, _) = location.backends(watch).unwrap();
    let mut packs = backends
        .repository()
        .list_with_size(FileType::Pack)
        .unwrap();
    packs.sort_unstable();
    packs
}

#[test]
fn webdav_packs_are_listed_several_folders_at_a_time() {
    let (url, asked) = server();
    let listed = packs(&webdav(url, &[]), &Watch::default());

    let expected = PACKS.map(|(folder, size)| (name(folder).parse().unwrap(), size));
    assert_eq!(listed, expected);
    let mut asked = asked.lock().unwrap();
    asked.folders.sort_unstable();
    let folders: Vec<_> = (0..=255)
        .map(|folder| format!("/dav/repo/data/{folder:02x}/"))
        .collect();
    assert_eq!(asked.folders, folders, "each folder once");
    assert!((2..=AT_ONCE).contains(&asked.most), "{}", asked.most);
}

#[test]
fn a_lower_connections_option_holds_for_the_folders() {
    let (url, asked) = server();
    let listed = packs(&webdav(url, &[("connections", "2")]), &Watch::default());
    assert_eq!(listed.len(), PACKS.len());
    let most = asked.lock().unwrap().most;
    assert!(most <= 2, "{most}");
}

#[test]
fn listing_the_packs_counts_the_folders() {
    use rustic_core::{ProgressBars, ProgressType};

    let (url, _) = server();
    let (watch, monitor) = (Watch::default(), Monitor::default());
    watch.set(Some(monitor.clone()));
    let progress = watch.progress(ProgressType::Spinner, "getting packs from repository...");
    packs(&webdav(url, &[]), &watch);
    assert_eq!(
        monitor.activity().cleanup,
        Some(CleanupStep::new(CleanupTask::List, FOLDERS, FOLDERS))
    );
    progress.finish();
    assert_eq!(monitor.activity().cleanup, None);
}

#[test]
fn debug_output_hides_the_password() {
    let location = webdav("http://127.0.0.1:1/".into(), &[("password", "hunter2")]);
    let (backends, _) = location.backends(&Watch::default()).unwrap();
    assert!(!format!("{backends:?}").contains("hunter2"));
}
