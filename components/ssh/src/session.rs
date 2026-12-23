//! One client's SSH connection: the protocol and its channels, without the
//! network or the shells (lib.rs has those). `sunset` does the protocol.
//!
//! Nothing here waits. Whoever has the connection passes what came to
//! [`Session::input`], calls [`Session::step`] after every change, sends
//! what [`Session::output`] has, and serves each of
//! [`Session::take_requests`].

use crate::keys::Config;
use std::rc::Rc;
use sunset::event::Event;
use sunset::packets::PubKey;
use sunset::{ChanData, ChanHandle, Error, Runner, ServEvent, Server};

/// How many keys a client may offer. Agents offer all they have.
const MAX_REFUSED: u32 = 10;

/// The most input of a channel that waits. A script with more than that fails;
/// a client that copies files has to wait until it is saved.
const MAX_INPUT: usize = 1024 * 1024;

/// What a client asks a channel to run.
#[derive(Debug, PartialEq)]
pub enum Request {
    /// A shell on a terminal.
    Terminal,
    /// A shell without one: its input is lines to run.
    Script,
    /// A command. It gets no input, but `take_input` has what is typed if it
    /// `has_terminal`.
    Command { line: String, has_terminal: bool },
    /// Files to copy, with SFTP.
    Files,
}

struct Channel {
    handle: ChanHandle,
    has_terminal: bool,
    /// Whether it asked for one of the [`Request`]s: it can only once.
    is_started: bool,
    keeps_input: bool,
    /// Whether the client waits when much of it does.
    holds_back: bool,
    input: Vec<u8>,
    output: Vec<u8>,
    /// How its shell ended.
    status: Option<u32>,
    status_sent: bool,
}

pub struct Session {
    runner: Runner<'static, Server>,
    config: Rc<Config>,
    channels: Vec<Channel>,
    /// What the channels asked for, by number.
    requests: Vec<(u32, Request)>,
    /// The name of the key that was accepted last, and that of who logged in.
    accepted: Option<String>,
    user: Option<String>,
    refused: u32,
    is_over: bool,
}

impl Session {
    pub fn new(config: Rc<Config>) -> Session {
        Session {
            runner: Runner::new_server_owned(),
            config,
            channels: Vec::new(),
            requests: Vec::new(),
            accepted: None,
            user: None,
            refused: 0,
            is_over: false,
        }
    }

    /// The name of the key it logged in with, once it did.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// Whether the client is gone, or is no longer welcome.
    pub fn is_over(&self) -> bool {
        self.is_over
    }

    /// End it: nothing more will come from the client, or be taken from it.
    pub fn end(&mut self) {
        self.runner.close_input();
        self.is_over = true;
    }

    pub fn is_input_ready(&self) -> bool {
        self.runner.is_input_ready()
    }

    /// Take some of the `bytes` that came: how many.
    pub fn input(&mut self, bytes: &[u8]) -> Result<usize, String> {
        self.runner.input(bytes).map_err(shown)
    }

    /// What to send to the client.
    pub fn output(&mut self) -> &[u8] {
        self.runner.output_buf()
    }

    /// Forget `count` bytes of `output`, which were sent.
    pub fn sent(&mut self, count: usize) {
        self.runner.consume_output(count);
    }

    /// What was asked for since the last call, with the channels.
    pub fn take_requests(&mut self) -> Vec<(u32, Request)> {
        std::mem::take(&mut self.requests)
    }

    /// What was typed on a channel since the last call.
    pub fn take_input(&mut self, number: u32) -> Vec<u8> {
        self.channel(number)
            .map(|c| std::mem::take(&mut c.input))
            .unwrap_or_default()
    }

    /// Whether the client will type nothing more on a channel, after what
    /// `take_input` has.
    pub fn is_input_over(&self, number: u32) -> bool {
        let channel = self.channels.iter().find(|c| c.handle.num().0 == number);
        self.is_over || channel.is_none_or(|c| self.runner.is_channel_eof(&c.handle))
    }

    /// Whether nobody listens to a channel any more.
    pub fn is_closed(&self, number: u32) -> bool {
        let channel = self.channels.iter().find(|c| c.handle.num().0 == number);
        self.is_over || channel.is_none_or(|c| self.runner.is_channel_closed(&c.handle))
    }

    /// Show `bytes` on a channel.
    pub fn show(&mut self, number: u32, bytes: &[u8]) {
        if let Some(channel) = self.channel(number) {
            channel.output.extend(bytes);
        }
    }

    /// How much a channel has yet to show.
    pub fn unshown(&mut self, number: u32) -> usize {
        self.channel(number).map_or(0, |c| c.output.len())
    }

    /// Close a channel once it has shown everything: its shell ended with
    /// `status`.
    pub fn finish(&mut self, number: u32, status: u32) {
        if let Some(channel) = self.channel(number) {
            channel.status = Some(status);
        }
    }

    fn channel(&mut self, number: u32) -> Option<&mut Channel> {
        self.channels.iter_mut().find(|c| c.handle.num().0 == number)
    }

    /// Do all there is to do for now. After an error the session is over.
    pub fn step(&mut self) -> Result<(), String> {
        if self.is_over {
            return Ok(());
        }
        let result = self.steps();
        if result.is_err() {
            self.end();
        }
        result
    }

    fn steps(&mut self) -> Result<(), String> {
        loop {
            let has_event = self.event().map_err(shown)?;
            if self.refused > MAX_REFUSED {
                return Err("it offered too many keys".into());
            }
            let has_moved = self.move_data()?;
            if self.is_over || !(has_event || has_moved) {
                return Ok(());
            }
        }
    }

    /// Handle the next event, if there is one.
    fn event(&mut self) -> Result<bool, Error> {
        let event = match self.runner.progress()? {
            Event::Serv(event) => event,
            Event::Progressed => return Ok(true),
            _ => return Ok(false),
        };
        match event {
            ServEvent::Hostkeys(ask) => ask.hostkeys(&[&self.config.host])?,
            ServEvent::FirstAuth(mut ask) => {
                ask.set_auth_methods(false, true)?;
                ask.reject()?;
            }
            ServEvent::PasswordAuth(ask) => {
                self.refused += 1;
                ask.reject()?;
            }
            // The client asks about a key first, then signs with it: sunset
            // checks the signature before it asks here again.
            ServEvent::PubkeyAuth(ask) => {
                let known = match ask.pubkey()? {
                    PubKey::Ed25519(offered) => self.config.users.iter().find(|u| u.key == offered.key.0),
                    _ => None,
                };
                match known {
                    Some(user) => {
                        self.accepted = Some(user.name.clone());
                        ask.allow()?;
                    }
                    None => {
                        self.refused += 1;
                        ask.reject()?;
                    }
                }
            }
            ServEvent::Authenticated => self.user = self.accepted.take(),
            ServEvent::OpenSession(ask) => {
                // Dropping the event refuses it.
                if self.user.is_some() {
                    let handle = ask.accept()?;
                    self.channels.push(Channel {
                        handle,
                        has_terminal: false,
                        is_started: false,
                        keeps_input: true,
                        holds_back: false,
                        input: Vec::new(),
                        output: Vec::new(),
                        status: None,
                        status_sent: false,
                    });
                }
            }
            ServEvent::SessionPty(ask) => {
                let number = ask.channel();
                match self.channels.iter_mut().find(|c| c.handle.num() == number) {
                    Some(channel) if !channel.is_started => {
                        channel.has_terminal = true;
                        ask.succeed()?;
                    }
                    _ => ask.fail()?,
                }
            }
            ServEvent::SessionShell(ask) => {
                let number = ask.channel();
                match self.channels.iter_mut().find(|c| c.handle.num() == number) {
                    Some(channel) if !channel.is_started => {
                        channel.is_started = true;
                        let request = match channel.has_terminal {
                            true => Request::Terminal,
                            false => Request::Script,
                        };
                        self.requests.push((number.0, request));
                        ask.succeed()?;
                    }
                    _ => ask.fail()?,
                }
            }
            ServEvent::SessionExec(ask) => {
                let number = ask.channel();
                let command = ask.command().map(str::to_string);
                match (
                    self.channels.iter_mut().find(|c| c.handle.num() == number),
                    command,
                ) {
                    (Some(channel), Ok(line)) if !channel.is_started => {
                        channel.is_started = true;
                        let has_terminal = channel.has_terminal;
                        channel.keeps_input = has_terminal;
                        channel.input.clear();
                        self.requests
                            .push((number.0, Request::Command { line, has_terminal }));
                        ask.succeed()?;
                    }
                    _ => ask.fail()?,
                }
            }
            ServEvent::SessionSubsystem(ask) => {
                let number = ask.channel();
                let is_known = matches!(ask.command(), Ok("sftp"));
                match self.channels.iter_mut().find(|c| c.handle.num() == number) {
                    Some(channel) if is_known && !channel.is_started => {
                        channel.is_started = true;
                        channel.holds_back = true;
                        self.requests.push((number.0, Request::Files));
                        ask.succeed()?;
                    }
                    _ => ask.fail()?,
                }
            }
            // The shell has no environment, and does not know its terminal's
            // size.
            ServEvent::SessionEnv(ask) => ask.fail()?,
            ServEvent::SessionWinChange(_) => {}
            ServEvent::Defunct => self.is_over = true,
            ServEvent::PollAgain => {}
        }
        Ok(true)
    }

    /// Move what was typed out of the protocol, and what is shown into it:
    /// whether anything moved.
    fn move_data(&mut self) -> Result<bool, String> {
        let mut has_moved = false;
        let runner = &mut self.runner;
        // What was typed is always taken: the client's next message waits
        // behind it, and could be the one that makes room for output. A
        // client that copies files has room for the answers to all it sent.
        while let Some((number, kind, len)) = runner.read_channel_ready() {
            let Some(channel) = self.channels.iter_mut().find(|c| c.handle.num() == number) else {
                break;
            };
            if channel.holds_back && channel.input.len() >= MAX_INPUT {
                break;
            }
            let mut bytes = vec![0; len];
            let count = runner
                .read_channel(&channel.handle, kind, &mut bytes)
                .map_err(shown)?;
            if count == 0 {
                break;
            }
            has_moved = true;
            if channel.keeps_input {
                channel.input.extend(&bytes[..count]);
                if !channel.holds_back && channel.input.len() > MAX_INPUT {
                    return Err("its input is too long".into());
                }
            }
        }
        let mut i = 0;
        while i < self.channels.len() {
            let channel = &mut self.channels[i];
            let is_closed = runner.is_channel_closed(&channel.handle);
            while !is_closed && !channel.output.is_empty() {
                match runner.write_channel(&channel.handle, ChanData::Normal, &channel.output) {
                    Ok(0) => break,
                    Ok(count) => {
                        channel.output.drain(..count);
                        has_moved = true;
                    }
                    Err(e) if is_busy(&e) => break,
                    Err(e) => return Err(shown(e)),
                }
            }
            let is_done = match channel.status {
                _ if is_closed => channel.status.is_some() || !channel.is_started,
                Some(status) if channel.output.is_empty() => {
                    if !channel.status_sent {
                        match runner.channel_exit_status(&channel.handle, status) {
                            Ok(()) => channel.status_sent = true,
                            Err(e) if is_busy(&e) => {}
                            Err(e) => return Err(shown(e)),
                        }
                    }
                    channel.status_sent
                }
                _ => false,
            };
            if is_done {
                let channel = self.channels.remove(i);
                runner.channel_done(channel.handle).map_err(shown)?;
                has_moved = true;
            } else {
                i += 1;
            }
        }
        Ok(has_moved)
    }
}

/// Whether it can be tried again once there is room.
fn is_busy(error: &Error) -> bool {
    matches!(error, Error::BusySend { .. } | Error::NoRoom { .. })
}

fn shown(error: Error) -> String {
    format!("the SSH protocol failed: {error}")
}

#[cfg(test)]
mod tests;
