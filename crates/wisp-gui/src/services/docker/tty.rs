//! One attached exec per window. Dropping the output receiver cancels connection,
//! input and resize together, including while the upgrade is in progress.
use bollard::exec::{CreateExecOptions, ResizeExecOptions, StartExecOptions, StartExecResults};
use bytes::Bytes;
use futures_util::StreamExt;
use std::num::NonZeroU16;
use tokio::{
    io::AsyncWriteExt,
    sync::{mpsc, watch},
};

use super::BollardApi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub rows: NonZeroU16,
    pub cols: NonZeroU16,
}

impl Size {
    pub fn new(rows: i32, cols: i32) -> Self {
        Self {
            rows: NonZeroU16::new(rows.clamp(2, 120) as u16).unwrap_or(NonZeroU16::MIN),
            cols: NonZeroU16::new(cols.clamp(4, 300) as u16).unwrap_or(NonZeroU16::MIN),
        }
    }

    fn options(self) -> ResizeExecOptions {
        ResizeExecOptions {
            height: self.rows.get(),
            width: self.cols.get(),
        }
    }
}

pub struct Session {
    pub output: mpsc::Receiver<Result<Bytes, String>>,
    pub input: mpsc::Sender<Vec<u8>>,
    pub size: watch::Sender<Size>,
}

pub struct Attach {
    id: String,
    shell: &'static str,
    output: mpsc::Sender<Result<Bytes, String>>,
    input: mpsc::Receiver<Vec<u8>>,
    size: watch::Receiver<Size>,
}

pub fn connect(id: String, shell: &str, size: Size) -> Option<(Session, Attach)> {
    let shell = match shell {
        "sh" => "sh",
        "bash" => "bash",
        "zsh" => "zsh",
        _ => return None,
    };
    let (writer, input) = mpsc::channel(128);
    let (output, reader) = mpsc::channel(32);
    let (resize, size) = watch::channel(size);
    Some((
        Session {
            output: reader,
            input: writer,
            size: resize,
        },
        Attach {
            id,
            shell,
            output,
            input,
            size,
        },
    ))
}

fn options(shell: &str) -> CreateExecOptions<&str> {
    CreateExecOptions {
        attach_stdin: Some(true),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        tty: Some(true),
        cmd: Some(vec![shell]),
        env: Some(vec!["TERM=xterm-256color"]),
        ..Default::default()
    }
}

async fn exec(api: &BollardApi, request: Attach) -> Result<(), String> {
    let Attach {
        id,
        shell,
        output,
        mut input,
        mut size,
    } = request;
    let client = &api.docker;
    let created = client
        .create_exec(&id, options(shell))
        .await
        .map_err(|e| e.to_string())?;
    let start = StartExecOptions {
        tty: true,
        ..Default::default()
    };
    let StartExecResults::Attached {
        output: mut reader,
        input: mut writer,
    } = client
        .start_exec(&created.id, Some(start))
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Docker did not attach the terminal.".into());
    };
    let read = async {
        while let Some(chunk) = reader.next().await {
            if output
                .send(Ok(chunk.map_err(|e| e.to_string())?.into_bytes()))
                .await
                .is_err()
            {
                break;
            }
        }
        Ok(())
    };
    let write = async {
        while let Some(bytes) = input.recv().await {
            writer.write_all(&bytes).await.map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    let resize = async {
        loop {
            let options = size.borrow_and_update().options();
            client
                .resize_exec(&created.id, options)
                .await
                .map_err(|e| e.to_string())?;
            if size.changed().await.is_err() {
                return Ok(());
            }
        }
    };
    tokio::select! { result=read=>result, result=write=>result, result=resize=>result }
}

pub async fn run(api: Option<BollardApi>, mut requests: mpsc::Receiver<Attach>) {
    let Some(api) = api else { return };
    while let Some(request) = requests.recv().await {
        let output = request.output.clone();
        tokio::select! {
            biased;
            _ = output.closed()=>{},
            result=exec(&api,request)=>if let Err(error)=result {
                let _=output.send(Err(error)).await;
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_allowed_shells_and_latest_size_reach_the_exec() {
        let size = Size::new(0, 0);
        assert!(connect("id".into(), "sh -c anything", size).is_none());
        let (session, mut job) = connect("id".into(), "bash", size).unwrap();
        let create = options(job.shell);
        assert_eq!(create.cmd, Some(vec!["bash"]));
        assert_eq!(create.tty, Some(true));
        assert_eq!(create.attach_stdin, Some(true));
        session.size.send_replace(Size::new(24, 80));
        session.size.send_replace(Size::new(42, 130));
        let options = job.size.borrow_and_update().options();
        assert_eq!((options.height, options.width), (42, 130));
        drop(session);
        assert!(job.output.is_closed());
        assert_eq!(job.input.recv().await, None);
    }
}
