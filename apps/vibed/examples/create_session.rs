//! Create a project (if missing) and a session from a script, e.g. to set
//! up screenshots: `create_session SOCKET PROJECT AGENT`. Prints the id.

use vibe_proto::{ClientMsg, ServerMsg};
use vibe_transport::Client;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(
        args.len() == 4,
        "usage: create_session SOCKET PROJECT AGENT"
    );
    let c = Client::connect_local(&args[1]).await?;
    c.handshake().await?;
    let _ = c
        .request(ClientMsg::OpenProject {
            project_id: args[2].clone(),
        })
        .await?;
    match c
        .request(ClientMsg::CreateSession {
            project_id: args[2].clone(),
            base: None,
            agent: Some(args[3].clone()),
            prompt: None,
            chat: false,
        })
        .await?
    {
        ServerMsg::SessionCreated(info) => println!("{}", info.id),
        other => anyhow::bail!("unexpected {other:?}"),
    }
    Ok(())
}
