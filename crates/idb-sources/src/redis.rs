//! Redis 연결 하나와 명령 실행. Go `internal/db/backend.go` 의 Clients.Redis·RedisConn.Run 과 go-redis v9 의 접속 절차를 맞춘다.
//! 접속은 HELLO 3(RESP3)을 먼저 보내고, 서버가 오류로 답하면 RESP2 로 보고 AUTH·SELECT 한다. 값 글은 go-redis 가 돌려주는
//! Go 값을 fmt.Print 한 것과 같다(정수·실수·불리언·배열·맵).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use idb_core::project::{Conn as ConnInfo, go_atoi, go_quote};
use idb_core::result::{MAX_CELL_BYTES, MAX_ROWS, QueryResult, to_valid_utf8};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::Error;
use crate::net::{Stream, dial, io_reason, resolve};
use crate::tls::{Verify, handshake};

/// Redis string 값은 앞 1MiB 만 보여 준다(E63)
const MAX_STRING_BYTES: usize = 1 << 20;
const DIAL_TIMEOUT: Duration = Duration::from_secs(3);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 평문·TLS 시도 하나의 한도(접속·HELLO·PING 까지)
const PING_TIMEOUT: Duration = Duration::from_secs(3);

// 답 하나의 상한. go-redis 는 상한 없이 재귀로 읽지만, 깨졌거나 악의적인 서버가 스택·메모리를 다 쓰게 두지 않는다.
// 실제 Redis 답은 이 값들에 한참 못 미친다(중첩은 XREAD·COMMAND DOCS 도 10단 안팎).
/// 배열·맵·속성 중첩 깊이
const MAX_DEPTH: usize = 64;
/// bulk 문자열 하나. Redis proto-max-bulk-len 기본값(512MB)과 같다
const MAX_BULK_BYTES: usize = 512 << 20;
/// 답 하나에서 읽는 bulk·줄 바이트 합
const MAX_REPLY_BYTES: usize = 1 << 30;
/// 답 하나의 배열·맵 원소 수 합(값 하나가 수십 바이트라 메모리 1GiB 안쪽이다)
const MAX_REPLY_ELEMENTS: usize = 16 << 20;
/// 상태·오류·길이 줄 하나
const MAX_LINE_BYTES: usize = 1 << 20;

/// go-redis 가 돌려주는 값이다. 상태 줄·bulk·verbatim 은 모두 Str 이다.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Nil,
    Str(Vec<u8>),
    Int(i64),
    Float(f64),
    Bool(bool),
    BigInt(String),
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
    /// 배열·맵 안에 든 오류 응답이다. 맨 위 오류는 Reply::Error 다
    Error(String),
}

/// 답 하나다. 맨 위 오류 응답은 글 그대로(`ERR …`) 싣는다.
enum Reply {
    Value(Value),
    Error(String),
}

/// 접속 시도의 실패다. Reply 는 서버가 RESP 로 답했다는 뜻이라 평문 서버로 본다(NOAUTH 등).
enum PingError {
    Io(Error),
    Reply(String),
}

impl PingError {
    fn into_error(self) -> Error {
        match self {
            PingError::Io(e) => e,
            PingError::Reply(s) => Error::Other(s),
        }
    }
}

/// 연결 설정이다. 비밀번호가 있어 Debug 를 두지 않는다.
#[derive(Clone)]
struct Options {
    host: String,
    port: u16,
    user: String,
    password: String,
    db: i64,
}

type ReplyFuture<'a> = Pin<Box<dyn Future<Output = Result<Reply, Error>> + Send + 'a>>;

pub struct RedisConn {
    stream: Stream,
    rbuf: Vec<u8>,
    pos: usize,
    /// 지금 읽는 답에 남은 바이트·원소 예산
    left_bytes: usize,
    left_elems: usize,
}

impl RedisConn {
    /// 평문 PING 을 먼저 하고, 3초 안에 답이 없으면 TLS 로 다시 붙는다. 접속에 TLS 이름이 있으면 바로 TLS 로 붙는다(명세 R4.4).
    /// ElastiCache 인증서는 *.cache.amazonaws.com 이라 .local 별칭과 맞지 않으므로 서버 이름은 CNAME 대상을 쓴다(명세 R4.3).
    pub async fn open(c: &ConnInfo) -> Result<RedisConn, Error> {
        let c = &crate::secret::resolve(c).await?;
        let r = Self::open_resolved(c).await;
        if r.as_ref().is_err_and(|e| e.to_string().contains("WRONGPASS")) {
            crate::secret::forget(c);
        }
        r
    }

    async fn open_resolved(c: &ConnInfo) -> Result<RedisConn, Error> {
        let port = if c.port == 0 { 6379 } else { c.port };
        let db = if c.db.is_empty() {
            0
        } else {
            go_atoi(&c.db).ok_or_else(|| Error::msg(format!("invalid redis db {} for {}", go_quote(&c.db), c.name)))?
        };
        let opts = Options {
            host: c.host.clone(),
            port,
            user: c.user.clone(),
            password: c.password.clone(),
            db,
        };
        // 포트 포워딩한 127.0.0.1 처럼 CNAME 으로 이름을 알 수 없는 접속은 이름을 적어 두고 TLS 로만 붙는다
        if !c.tls_name.is_empty() {
            return ping(&opts, Some(&c.tls_name)).await.map_err(PingError::into_error);
        }
        // 평문 시도는 비밀번호 없이 한다. TLS 전용 서버에 비밀번호를 평문으로 흘리지 않기 위해서다
        let probe = Options {
            user: String::new(),
            password: String::new(),
            ..opts.clone()
        };
        let plain_err = match ping(&probe, None).await {
            // 평문으로 답했다(인증 불필요 또는 NOAUTH). 이제 비밀번호를 넣어 평문으로 붙는다(명세 R4.3 예외)
            Ok(c) => {
                c.close().await;
                return ping(&opts, None).await.map_err(PingError::into_error);
            }
            Err(PingError::Reply(_)) => return ping(&opts, None).await.map_err(PingError::into_error),
            Err(PingError::Io(e)) => e,
        };
        // CNAME 이 없으면 호스트 이름 그대로 검증한다
        let name = crate::dns::lookup_cname(&c.host).await.unwrap_or_else(|| c.host.clone());
        ping(&opts, Some(&name))
            .await
            .map_err(|e| Error::msg(format!("plain: {plain_err} / tls: {}", e.into_error())))
    }

    /// 명령 하나를 보내고 값을 그대로 돌려준다. 맨 위 오류 응답은 Err 다.
    pub async fn value(&mut self, args: &[String]) -> Result<Value, Error> {
        match self.command(args).await? {
            Reply::Value(v) => Ok(v),
            Reply::Error(e) => Err(Error::Other(e)),
        }
    }

    /// 명령 하나를 보내고 결과를 표·글로 만든다.
    /// 사용자가 직접 친 명령이라 서버 응답 크기는 막지 않고, 화면에 싣는 줄 수와 칸 크기만 제한한다(E63).
    pub async fn run(&mut self, args: &[String]) -> Result<QueryResult, Error> {
        let start = std::time::Instant::now();
        let v = match self.command(args).await? {
            Reply::Value(v) => v,
            Reply::Error(e) => return Err(Error::Other(e)),
        };
        let mut res = QueryResult::default();
        match v {
            Value::Array(items) => {
                res.cols = vec!["#".into(), "value".into()];
                for (i, e) in items.iter().enumerate() {
                    if i >= MAX_ROWS {
                        res.truncated = true;
                        break;
                    }
                    res.rows.push(vec![i.to_string(), format_cell(e)]);
                }
            }
            Value::Map(pairs) => {
                res.cols = vec!["key".into(), "value".into()];
                // Go map 은 같은 키를 하나로 접는다(뒤 값이 이긴다)
                let mut rows: Vec<Vec<String>> = Vec::new();
                for (k, e) in &pairs {
                    let key = format_cell(k);
                    match rows.iter_mut().find(|r| r[0] == key) {
                        Some(r) => r[1] = format_cell(e),
                        None => rows.push(vec![key, format_cell(e)]),
                    }
                }
                if rows.len() > MAX_ROWS {
                    // 맵은 순서가 없어 앞 1,000개가 정렬상 앞이라는 보장은 없다
                    rows.truncate(MAX_ROWS);
                    res.truncated = true;
                }
                rows.sort_by(|a, b| a[0].cmp(&b[0]));
                res.rows = rows;
            }
            other => {
                // string 은 칸 상한(64KiB)이 아니라 1MiB 까지 보여 준다
                // 다른 값은 format_cell 이 64KiB 에서 자른다
                let v = match &other {
                    Value::Str(b) if b.len() > MAX_STRING_BYTES => {
                        res.truncated = true;
                        format!(
                            "{}\n\n… {}바이트 중 앞 {MAX_STRING_BYTES}바이트만 보여 줌",
                            to_valid_utf8(&b[..MAX_STRING_BYTES]),
                            b.len()
                        )
                    }
                    Value::Str(b) => String::from_utf8_lossy(b).into_owned(),
                    _ => format_cell(&other),
                };
                res.text = pretty_json(&v);
            }
        }
        res.elapsed = start.elapsed();
        Ok(res)
    }

    fn new(stream: Stream) -> RedisConn {
        RedisConn {
            stream,
            rbuf: Vec::with_capacity(4096),
            pos: 0,
            left_bytes: MAX_REPLY_BYTES,
            left_elems: MAX_REPLY_ELEMENTS,
        }
    }

    async fn connect(o: &Options, tls_name: Option<&str>) -> Result<RedisConn, PingError> {
        let io = |e: String| PingError::Io(Error::msg(e));
        let addrs = resolve(&o.host, o.port).await.map_err(|e| io(format!("dial tcp: {e}")))?;
        let mut last = String::new();
        let mut tcp = None;
        for addr in addrs {
            match tokio::time::timeout(DIAL_TIMEOUT, dial(addr)).await {
                Ok(Ok(s)) => {
                    tcp = Some(s);
                    break;
                }
                Ok(Err(e)) => last = e,
                Err(_) => last = format!("dial tcp {addr}: i/o timeout"),
            }
        }
        let tcp = tcp.ok_or_else(|| io(last))?;
        let stream = match tls_name {
            None => Stream::Plain(tcp),
            Some(name) => Stream::Tls(Box::new(handshake(tcp, name, Verify::Full).await.map_err(io)?)),
        };
        let mut c = RedisConn::new(stream);
        c.init(o).await?;
        Ok(c)
    }

    /// go-redis initConn: HELLO 3 [AUTH] 가 서버 오류면 HELLO 를 모르는 서버로 보고 AUTH·SELECT 를 보낸다.
    async fn init(&mut self, o: &Options) -> Result<(), PingError> {
        let mut hello = vec!["hello".to_string(), "3".to_string()];
        if !o.password.is_empty() {
            let user = if o.user.is_empty() { "default" } else { o.user.as_str() };
            hello.extend(["auth".to_string(), user.to_string(), o.password.clone()]);
        }
        let auth = matches!(self.command(&hello).await.map_err(PingError::Io)?, Reply::Value(_));
        if !auth && !o.password.is_empty() {
            let mut cmd = vec!["auth".to_string()];
            if !o.user.is_empty() {
                cmd.push(o.user.clone());
            }
            cmd.push(o.password.clone());
            if let Reply::Error(e) = self.command(&cmd).await.map_err(PingError::Io)? {
                return Err(PingError::Reply(e));
            }
        }
        if o.db > 0
            && let Reply::Error(e) = self
                .command(&["select".to_string(), o.db.to_string()])
                .await
                .map_err(PingError::Io)?
        {
            return Err(PingError::Reply(e));
        }
        Ok(())
    }

    async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(1), self.stream.shutdown()).await;
    }

    /// 명령 하나를 보내고 답 하나를 읽는다. 입출력 실패만 Err 다.
    async fn command(&mut self, args: &[String]) -> Result<Reply, Error> {
        let mut buf = format!("*{}\r\n", args.len()).into_bytes();
        for a in args {
            buf.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
            buf.extend_from_slice(a.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
        self.stream.write_all(&buf).await.map_err(|e| Error::msg(io_reason(&e)))?;
        self.stream.flush().await.map_err(|e| Error::msg(io_reason(&e)))?;
        (self.left_bytes, self.left_elems) = (MAX_REPLY_BYTES, MAX_REPLY_ELEMENTS);
        tokio::time::timeout(READ_TIMEOUT, self.read_reply(0))
            .await
            .map_err(|_| Error::msg("i/o timeout"))?
    }

    // ─── RESP 읽기 (go-redis proto.Reader) ───

    async fn fill(&mut self) -> Result<(), Error> {
        if self.pos > 0 && self.pos == self.rbuf.len() {
            self.rbuf.clear();
            self.pos = 0;
        }
        // 읽을 칸을 스택이 아니라 버퍼에 둔다. 답을 재귀로 읽어 깊이마다 이 함수의 상태가 쌓인다
        self.rbuf.reserve(8192);
        match self.stream.read_buf(&mut self.rbuf).await {
            Ok(0) => Err(Error::msg("EOF")),
            Ok(_) => Ok(()),
            Err(e) => Err(Error::msg(io_reason(&e))),
        }
    }

    /// \r\n 을 뗀 한 줄이다.
    async fn read_line(&mut self) -> Result<Vec<u8>, Error> {
        loop {
            // 큰 bulk 를 읽은 뒤에는 버퍼에 긴 줄이 통째로 들어와 있을 수 있어, 찾는 범위와 줄 길이를 상한·예산으로 먼저 본다
            let window = &self.rbuf[self.pos..self.rbuf.len().min(self.pos + MAX_LINE_BYTES + 1)];
            if let Some(i) = window.iter().position(|&b| b == b'\n') {
                self.spend(i + 1)?;
                let line = self.rbuf[self.pos..self.pos + i + 1].to_vec();
                self.pos += i + 1;
                if line.len() <= 2 || line[line.len() - 2] != b'\r' {
                    return Err(Error::msg(format!(
                        "redis: invalid reply: {}",
                        go_quote(&String::from_utf8_lossy(&line))
                    )));
                }
                return Ok(line[..line.len() - 2].to_vec());
            }
            if self.rbuf.len() - self.pos > MAX_LINE_BYTES {
                return Err(Error::msg("redis: reply line too long"));
            }
            self.fill().await?;
        }
    }

    /// 답 예산에서 n 바이트를 쓴다.
    fn spend(&mut self, n: usize) -> Result<(), Error> {
        self.left_bytes = self
            .left_bytes
            .checked_sub(n)
            .ok_or_else(|| Error::msg(format!("redis: reply exceeds {MAX_REPLY_BYTES} bytes")))?;
        Ok(())
    }

    /// 답 예산에서 원소 n 개를 쓴다.
    fn spend_elems(&mut self, n: usize) -> Result<(), Error> {
        self.left_elems = self
            .left_elems
            .checked_sub(n)
            .ok_or_else(|| Error::msg(format!("redis: reply exceeds {MAX_REPLY_ELEMENTS} elements")))?;
        Ok(())
    }

    async fn read_n(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        if n > MAX_BULK_BYTES {
            return Err(Error::msg(format!("redis: bulk string exceeds {MAX_BULK_BYTES} bytes")));
        }
        let want = n.checked_add(2).ok_or_else(|| Error::msg("redis: invalid bulk length"))?;
        self.spend(want)?;
        while self.rbuf.len() - self.pos < want {
            self.fill().await?;
        }
        let v = self.rbuf[self.pos..self.pos + n].to_vec();
        self.pos += n + 2;
        Ok(v)
    }

    /// 답 하나를 읽는다. depth 는 배열·맵·속성 중첩 깊이다.
    fn read_reply(&mut self, depth: usize) -> ReplyFuture<'_> {
        Box::pin(async move {
            if depth > MAX_DEPTH {
                return Err(Error::msg(format!("redis: reply nested deeper than {MAX_DEPTH}")));
            }
            let line = self.read_line().await?;
            let body = String::from_utf8_lossy(&line[1..]).into_owned();
            let len = || -> Result<Option<usize>, Error> {
                if body == "-1" {
                    return Ok(None);
                }
                body.parse::<usize>()
                    .map(Some)
                    .map_err(|_| Error::msg(format!("redis: invalid reply: {}", go_quote(&body))))
            };
            let v = match line[0] {
                b'-' => return Ok(Reply::Error(body)),
                b'+' => Value::Str(line[1..].to_vec()),
                b':' => Value::Int(body.parse().map_err(|e: std::num::ParseIntError| Error::msg(e.to_string()))?),
                b',' => Value::Float(match body.as_str() {
                    "inf" => f64::INFINITY,
                    "-inf" => f64::NEG_INFINITY,
                    "nan" | "-nan" => f64::NAN,
                    s => s.parse().map_err(|e: std::num::ParseFloatError| Error::msg(e.to_string()))?,
                }),
                b'#' => match body.as_str() {
                    "t" => Value::Bool(true),
                    "f" => Value::Bool(false),
                    _ => return Err(Error::msg(format!("redis: can't parse bool reply: {}", go_quote(&body)))),
                },
                b'(' => Value::BigInt(body),
                b'_' => Value::Nil,
                b'$' | b'=' | b'!' => match len()? {
                    None => Value::Nil,
                    Some(n) => {
                        let s = self.read_n(n).await?;
                        match line[0] {
                            b'!' => return Ok(Reply::Error(String::from_utf8_lossy(&s).into_owned())),
                            // verbatim 은 "txt:" 같은 형식 머리를 뗀다
                            b'=' if s.len() >= 4 && s[3] == b':' => Value::Str(s[4..].to_vec()),
                            b'=' => return Err(Error::msg("redis: can't parse verbatim string reply")),
                            _ => Value::Str(s),
                        }
                    }
                },
                b'*' | b'~' | b'>' => match len()? {
                    None => Value::Nil,
                    Some(n) => {
                        self.spend_elems(n)?;
                        let mut items = Vec::with_capacity(n.min(1024));
                        for _ in 0..n {
                            items.push(match self.read_reply(depth + 1).await? {
                                Reply::Value(v) => v,
                                Reply::Error(e) => Value::Error(e),
                            });
                        }
                        Value::Array(items)
                    }
                },
                b'%' | b'|' => {
                    let n = len()?.unwrap_or(0);
                    self.spend_elems(n.checked_mul(2).ok_or_else(|| Error::msg("redis: invalid map length"))?)?;
                    let mut pairs = Vec::with_capacity(n.min(1024));
                    for _ in 0..n {
                        let k = match self.read_reply(depth + 1).await? {
                            Reply::Value(v) => v,
                            Reply::Error(e) => return Ok(Reply::Error(e)),
                        };
                        let v = match self.read_reply(depth + 1).await? {
                            Reply::Value(v) => v,
                            Reply::Error(e) => Value::Error(e),
                        };
                        pairs.push((k, v));
                    }
                    if line[0] == b'|' {
                        // 속성은 버리고 뒤따르는 답을 읽는다
                        return self.read_reply(depth + 1).await;
                    }
                    Value::Map(pairs)
                }
                _ => {
                    return Err(Error::msg(format!(
                        "redis: can't parse {}",
                        go_quote(&String::from_utf8_lossy(&line))
                    )));
                }
            };
            Ok(Reply::Value(v))
        })
    }
}

/// 접속하고 PING 한다. 전체를 PING_TIMEOUT 안에 끝낸다(go-redis pingRedis 의 3초 컨텍스트).
async fn ping(o: &Options, tls_name: Option<&str>) -> Result<RedisConn, PingError> {
    let attempt = async {
        let mut c = RedisConn::connect(o, tls_name).await?;
        match c.command(&["ping".to_string()]).await.map_err(PingError::Io)? {
            Reply::Value(_) => Ok(c),
            Reply::Error(e) => Err(PingError::Reply(e)),
        }
    };
    match tokio::time::timeout(PING_TIMEOUT, attempt).await {
        Ok(r) => r,
        Err(_) => Err(PingError::Io(Error::msg("context deadline exceeded"))),
    }
}

// ─── 값 글 ───

/// 값을 글로 바꾸되 MAX_CELL_BYTES 를 넘으면 더 만들지 않는다(E63).
pub fn format_cell(v: &Value) -> String {
    let mut b = Vec::new();
    write_value(&mut b, v);
    if b.len() > MAX_CELL_BYTES {
        return format!("{}…(잘림)", to_valid_utf8(&b[..MAX_CELL_BYTES]));
    }
    String::from_utf8_lossy(&b).into_owned()
}

fn write_value(b: &mut Vec<u8>, v: &Value) {
    if b.len() > MAX_CELL_BYTES {
        return;
    }
    match v {
        Value::Nil => b.extend_from_slice(b"(nil)"),
        // 남은 예산만 복사한다
        Value::Str(s) => b.extend_from_slice(&s[..s.len().min(MAX_CELL_BYTES + 1 - b.len())]),
        Value::Map(pairs) => {
            b.push(b'{');
            for (k, e) in pairs {
                write_value(b, k);
                b.extend_from_slice(b": ");
                write_value(b, e);
                b.extend_from_slice(b", ");
                if b.len() > MAX_CELL_BYTES {
                    return;
                }
            }
            b.push(b'}');
        }
        Value::Array(items) => {
            b.push(b'[');
            for (i, e) in items.iter().enumerate() {
                if i > 0 {
                    b.extend_from_slice(b", ");
                }
                write_value(b, e);
                if b.len() > MAX_CELL_BYTES {
                    return;
                }
            }
            b.push(b']');
        }
        Value::Int(n) => b.extend_from_slice(n.to_string().as_bytes()),
        Value::Float(f) => b.extend_from_slice(go_float(*f).as_bytes()),
        Value::Bool(t) => b.extend_from_slice(if *t { b"true" } else { b"false" }),
        Value::BigInt(s) | Value::Error(s) => b.extend_from_slice(s.as_bytes()),
    }
}

/// Go fmt %v 의 float64 글이다: strconv 'g' 가장 짧은 자릿수이고, 지수가 -4 미만이거나 6 이상이면 e 표기(1e+06, 1e-05)다.
/// strconv 는 가장 짧은 자릿수일 때 e 표기 판정에 정밀도 6 을 쓴다.
fn go_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf".into() } else { "-Inf".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    // {:e} 는 가장 짧은 자릿수의 과학 표기다(1.5e-5)
    let sci = format!("{f:e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if !(-4..6).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        return format!("{mant}e{sign}{:02}", exp.abs());
    }
    let (neg, mant) = mant.strip_prefix('-').map_or((false, mant), |m| (true, m));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let point = exp + 1; // 소수점 앞 자릿수
    let s = if point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else if point as usize >= digits.len() {
        format!("{digits}{}", "0".repeat(point as usize - digits.len()))
    } else {
        format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
    };
    if neg { format!("-{s}") } else { s }
}

/// JSON 글이면 Go json.Indent(“”, “  ”)로 들여 쓴다. 토큰 글(숫자·문자열 이스케이프)은 그대로 둔다. JSON 이 아니면 그대로다.
pub fn pretty_json(s: &str) -> String {
    let t = s.trim();
    if !(t.starts_with('{') || t.starts_with('[')) || serde_json::from_str::<serde::de::IgnoredAny>(t).is_err() {
        return s.to_string();
    }
    let mut out = String::with_capacity(t.len() * 2);
    let mut depth = 0usize;
    let mut need_indent = false;
    let (mut in_str, mut esc) = (false, false);
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    for c in t.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if matches!(c, ' ' | '\t' | '\n' | '\r') {
            continue;
        }
        // 빈 객체·배열은 {}·[] 로 두려고 들여쓰기를 미룬다
        if need_indent && c != '}' && c != ']' {
            need_indent = false;
            depth += 1;
            newline(&mut out, depth);
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' | '[' => {
                need_indent = true;
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            '}' | ']' => {
                if need_indent {
                    need_indent = false;
                } else {
                    depth = depth.saturating_sub(1);
                    newline(&mut out, depth);
                }
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 값_글은_go_redis_값을_fmt_Print_한_것과_같다() {
        let v = Value::Array(vec![
            Value::Str(b"one".to_vec()),
            Value::Float(1.0),
            Value::Nil,
            Value::Int(-3),
            Value::Bool(true),
            Value::Error("ERR x".into()),
            Value::Map(vec![(Value::Str(b"k".to_vec()), Value::Float(0.5))]),
        ]);
        assert_eq!(format_cell(&v), "[one, 1, (nil), -3, true, ERR x, {k: 0.5, }]");
    }

    /// raw 를 그대로 보내는 가짜 서버에 붙어 답 하나를 읽는다.
    async fn read_raw(raw: Vec<u8>) -> Result<Reply, Error> {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let _ = s.write_all(&raw).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut c = RedisConn::new(Stream::Plain(tokio::net::TcpStream::connect(addr).await.unwrap()));
        let r = tokio::time::timeout(Duration::from_secs(2), c.read_reply(0)).await;
        r.unwrap_or_else(|_| Err(Error::msg("timed out")))
    }

    fn reply_err(r: Result<Reply, Error>) -> String {
        match r {
            Err(e) => e.to_string(),
            Ok(_) => "ok".into(),
        }
    }

    /// 첫 연결에서 받은 바이트를 돌려주고 끊는 가짜 서버에 c 로 붙는다.
    async fn first_bytes(mut c: ConnInfo) -> Vec<u8> {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        c.host = "127.0.0.1".into();
        c.port = l.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            buf.truncate(n);
            buf
        });
        let _ = tokio::time::timeout(Duration::from_secs(5), RedisConn::open(&c)).await;
        server.await.unwrap()
    }

    #[tokio::test]
    async fn TLS_이름이_있으면_평문_시도_없이_그_이름으로_TLS_로_붙는다() {
        let name = "master.stg-waem-valkey.urstc1.apn2.cache.amazonaws.com";
        let got = first_bytes(ConnInfo {
            name: "stg-waem-cache".into(),
            tls_name: name.into(),
            password: "pw-secret".into(),
            ..Default::default()
        })
        .await;
        assert_eq!(got.first(), Some(&0x16), "TLS ClientHello 로 시작한다");
        assert!(got.windows(name.len()).any(|w| w == name.as_bytes()), "SNI 가 TLS 이름이다");
        assert!(!got.windows(9).any(|w| w == b"pw-secret"));
        let plain = first_bytes(ConnInfo {
            name: "local".into(),
            ..Default::default()
        })
        .await;
        assert!(plain.starts_with(b"*"), "TLS 이름이 없으면 평문 PING 부터 한다");
    }

    #[tokio::test]
    async fn 깊게_중첩된_답은_오류다() {
        let mut raw = b"*1\r\n".repeat(MAX_DEPTH + 1);
        raw.extend_from_slice(b":1\r\n");
        assert_eq!(reply_err(read_raw(raw).await), "redis: reply nested deeper than 64");
        // 상한 안쪽은 읽는다
        let mut raw = b"*1\r\n".repeat(MAX_DEPTH);
        raw.extend_from_slice(b":1\r\n");
        assert!(read_raw(raw).await.is_ok());
    }

    #[tokio::test]
    async fn 넘치거나_너무_큰_길이는_오류다() {
        assert_eq!(
            reply_err(read_raw(b"$18446744073709551615\r\n".to_vec()).await),
            "redis: bulk string exceeds 536870912 bytes"
        );
        assert_eq!(
            reply_err(read_raw(b"$536870913\r\n".to_vec()).await),
            "redis: bulk string exceeds 536870912 bytes"
        );
        assert_eq!(
            reply_err(read_raw(b"*16777217\r\n".to_vec()).await),
            "redis: reply exceeds 16777216 elements"
        );
        assert_eq!(
            reply_err(read_raw(b"%9223372036854775808\r\n".to_vec()).await),
            "redis: invalid map length"
        );
        let mut long = vec![b'+'; MAX_LINE_BYTES + 10];
        long.push(b'x');
        assert_eq!(reply_err(read_raw(long).await), "redis: reply line too long");
    }

    #[tokio::test]
    async fn 버퍼에_이미_든_긴_줄도_상한을_넘으면_오류다() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let _keep = l.accept().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut c = RedisConn::new(Stream::Plain(tokio::net::TcpStream::connect(addr).await.unwrap()));
        // 앞서 큰 bulk 를 읽어 버퍼가 커진 뒤처럼, 줄 끝까지 이미 버퍼에 있다
        c.rbuf = [b"+".as_slice(), &vec![b'x'; MAX_LINE_BYTES + 10], b"\r\n"].concat();
        let r = tokio::time::timeout(Duration::from_secs(2), c.read_reply(0)).await.unwrap();
        assert_eq!(reply_err(r), "redis: reply line too long");
        // 상한 안쪽이어도 답 바이트 예산을 넘으면 오류다
        c.rbuf = b"+OK\r\n".to_vec();
        c.pos = 0;
        c.left_bytes = 3;
        let r = tokio::time::timeout(Duration::from_secs(2), c.read_reply(0)).await.unwrap();
        assert_eq!(reply_err(r), format!("redis: reply exceeds {MAX_REPLY_BYTES} bytes"));
    }

    #[test]
    fn 실수는_Go_fmt_Sprint_와_같다() {
        // go1 fmt.Sprint 로 찍은 값을 그대로 고정한다(%v 는 strconv 'g' 가장 짧은 자릿수, 지수 -4 미만·6 이상이면 e 표기)
        for (f, want) in [
            (1.0, "1"),
            (2.5, "2.5"),
            (1e6, "1e+06"),
            (1e20, "1e+20"),
            (1e21, "1e+21"),
            (123456789.0, "1.23456789e+08"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-0.000123, "-0.000123"),
            (1.5e-5, "1.5e-05"),
            (123456.789, "123456.789"),
            (1e5, "100000"),
            (999999.0, "999999"),
            (1234567.0, "1.234567e+06"),
            (12345678901234567890.0, "1.2345678901234567e+19"),
            (f64::INFINITY, "+Inf"),
            (f64::NAN, "NaN"),
        ] {
            assert_eq!(go_float(f), want, "{f}");
        }
    }

    #[test]
    fn 큰_문자열과_중첩_맵은_예산까지만_만든다() {
        let big = vec![b'x'; 8 << 20];
        let s = format_cell(&Value::Array(vec![
            Value::Str(big.clone()),
            Value::Map(vec![(Value::Str(b"k".to_vec()), Value::Str(big))]),
        ]));
        assert!(s.len() <= MAX_CELL_BYTES + 100 && s.ends_with("…(잘림)") && idb_core::result::is_capped_cell(&s));
    }

    #[test]
    fn JSON_은_Go_Indent_처럼_들여_쓰고_아니면_그대로다() {
        assert_eq!(
            pretty_json(r#" {"a":1,"b":[1, 2],"c":{},"d":[],"e":"x\"y, z"}"#),
            "{\n  \"a\": 1,\n  \"b\": [\n    1,\n    2\n  ],\n  \"c\": {},\n  \"d\": [],\n  \"e\": \"x\\\"y, z\"\n}"
        );
        assert_eq!(pretty_json("값 value"), "값 value");
        assert_eq!(pretty_json("{broken"), "{broken");
        assert_eq!(pretty_json("[1.50e3]"), "[\n  1.50e3\n]");
    }
}
