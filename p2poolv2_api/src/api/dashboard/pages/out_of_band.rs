// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The markup of "Get a transaction mined"
//! ([`crate::api::dashboard::out_of_band`]), and of what the overview shows
//! of it. It is written for someone who never heard of an out-of-band
//! service: it says "transaction" and "another miner", not "payload" and
//! "relayer".

use super::{
    Crumb, Site, Tab, block_href, count_of, dashboard_crumb, fmt_count, fmt_duration, fmt_sats,
    kpi_card, layout, short, stat,
};
use crate::api::dashboard::out_of_band::visit::Terms;
use crate::api::dashboard::out_of_band::{Checked, FORM, Outcome, PAGE, Way};
use crate::api::dashboard::reload::Loading;
use bitcoin::Txid;
use maud::{Html, html};
use p2poolv2_lib::config::BitcoinCashNetwork;
use p2poolv2_lib::out_of_band::envelope::Note;
use p2poolv2_lib::out_of_band::note::{Claim, Purpose};
use p2poolv2_lib::out_of_band::notes::book::OWN_NOTE_BLOCKS;
use p2poolv2_lib::out_of_band::notes::{
    ErrandState, ErrandStatus, NotesStatus, RelayerStatus, Submitted,
};
use p2poolv2_lib::out_of_band::payload::{MAX_PACKAGE_TRANSACTIONS, MAX_TRANSACTION_SIZE};
use p2poolv2_lib::out_of_band::service::{Accepted, OutOfBandStatus, Placed, Refused};
use p2poolv2_lib::out_of_band::voucher;
use p2poolv2_lib::store::mined_payload::PoolIncome;

mod visitor;

pub(crate) const TITLE: &str = "Get a transaction mined";

/// Where a pressed button and "Look again" lead: to the button, with the
/// answer below it. From the top of the page the answer is out of sight on a
/// phone.
const ANSWER_ID: &str = "answer";

/// The guide the page's answers are the short form of.
const GUIDE: &str =
    "https://github.com/CyberAshven/BitcoinCash-p2poolv2/blob/main/docs/out-of-band/README.md";

/// What these transactions bring in.
pub(crate) struct ExtraFees {
    /// What the pool earned with them.
    pub(crate) income: PoolIncome,
    /// What the service holds, for the operator, when it has the time to say.
    pub(crate) service: Option<OutOfBandStatus>,
    /// What it trades with the pool, likewise.
    pub(crate) notes: Option<NotesStatus>,
}

/// Who reads the page.
pub(crate) enum Reader {
    /// The node's operator. Others can send from it too if it `is_public`.
    Operator { is_public: bool },
    /// Anyone else, on a public node, with what it asks of them; none while it
    /// cannot say.
    Visitor(Option<Box<Terms>>),
}

/// What the form holds.
#[derive(Default)]
pub(crate) struct Filled {
    /// What the box holds.
    pub(crate) transactions: String,
    /// A visitor's signature and the block its line ends with, to be sent
    /// again.
    pub(crate) voucher: Option<(String, u32)>,
    /// The operator's signature for the fast line, kept after a bad one.
    pub(crate) fast_signature: String,
    /// The operator's signature for the private line, kept after a bad one.
    pub(crate) private_signature: String,
}

/// Everything the page shows.
pub(crate) struct TransactionView {
    pub(crate) site: Site,
    /// Seconds from one block of the pool to the next, on average.
    pub(crate) pool_block_every: Option<f64>,
    /// None when the service is off.
    pub(crate) extra_fees: Option<ExtraFees>,
    /// The most inputs this node takes at once.
    pub(crate) max_inputs: usize,
    /// The Bitcoin Cash network the wallet signs its line for.
    pub(crate) network: Option<BitcoinCashNetwork>,
    /// The genesis share hash the wallet signs its line for.
    pub(crate) genesis: Option<bitcoin::BlockHash>,
    pub(crate) reader: Reader,
    pub(crate) filled: Filled,
    /// What came of the last button pressed.
    pub(crate) outcome: Option<Outcome>,
}

impl TransactionView {
    fn notes(&self) -> Option<&NotesStatus> {
        self.extra_fees.as_ref()?.notes.as_ref()
    }

    /// Whether no other node of the pool is connected, as far as this node had
    /// the time to say.
    fn is_alone(&self) -> bool {
        match &self.reader {
            Reader::Operator { .. } => self.notes().is_some_and(|notes| notes.peers == 0),
            Reader::Visitor(terms) => terms.as_ref().is_some_and(|terms| !terms.has_peers),
        }
    }

    /// How often the pool finds a block, for the middle of a sentence.
    fn pool_block_every(&self) -> Option<String> {
        self.pool_block_every
            .map(|seconds| fmt_duration(seconds as u64))
    }

    /// How many of its blocks the pool needed for one of the newest it mined,
    /// on average.
    fn pool_blocks_needed(&self) -> Option<f64> {
        let latest = &self.extra_fees.as_ref()?.income.latest;
        let blocks: u64 = latest.iter().map(|earned| earned.pool_blocks).sum();
        (!latest.is_empty()).then(|| blocks as f64 / latest.len() as f64)
    }
}

pub(crate) fn transaction(view: &TransactionView) -> Html {
    let body = html! {
        div.panel.transaction {
            h2 { (TITLE) }
            p {
                "Bitcoin Cash allows some transactions that its nodes do not pass on: with much data, "
                "very small outputs or more than 100,000 bytes. The miners of this pool put them in "
                "their blocks for the fee they pay."
            }
            @match (&view.extra_fees, &view.reader) {
                (None, _) => (service_off()),
                (Some(_), Reader::Operator { .. }) => (form(view)),
                (Some(_), Reader::Visitor(terms)) => (visitor::form(view, terms.as_deref())),
            }
        }
        @if let Some(extra_fees) = &view.extra_fees { (tiles(view, extra_fees)) }
        @if let Some(notes) = view.notes() {
            (sent_through_others(&notes.sent_through_relayers))
        }
        @if let Some(extra_fees) = &view.extra_fees { (mined_by_the_pool(&extra_fees.income)) }
        (questions(view))
    };
    layout(
        &view.site,
        TITLE,
        Tab::None,
        &[dashboard_crumb(), Crumb::here(TITLE)],
        &Loading::default(),
        body,
    )
}

/// What the overview shows while the service runs.
pub(crate) fn overview_panel(extra_fees: &ExtraFees) -> Html {
    let ExtraFees {
        income, service, ..
    } = extra_fees;
    html! {
        div.panel {
            h2 { "Extra fees " span.panel-note { "from transactions that nodes do not pass on" } }
            div.stat-list {
                (stat("Earned by the pool", html! { (fmt_sats(income.fees)) }))
                (stat("Transactions mined", html! { (fmt_count(income.payloads)) }))
                @if let Some(service) = service {
                    (stat("Waiting for a block", html! { (fmt_count(waiting(service))) }))
                    (stat("Largest fee waiting", html! { (fmt_sats(largest_fee(service))) }))
                }
            }
            div.panel-more { a href=(PAGE) { (TITLE) " →" } }
        }
    }
}

/// The transactions this node has ready for a block, or keeps until there is
/// room.
fn waiting(service: &OutOfBandStatus) -> u64 {
    (service.held + service.waiting) as u64
}

fn largest_fee(service: &OutOfBandStatus) -> u64 {
    service.largest_fee.max(service.largest_waiting_fee)
}

fn tiles(view: &TransactionView, extra_fees: &ExtraFees) -> Html {
    let ExtraFees {
        income,
        service,
        notes,
    } = extra_fees;
    let is_operator = matches!(view.reader, Reader::Operator { .. });
    html! {
        div.kpi-grid {
            (kpi_card("Extra fees the pool earned", fmt_sats(income.fees), "kpi-value-green", None,
                &[format!("{} mined", count_of(income.payloads, "transaction"))]))
            (kpi_card("The pool finds a block every",
                view.pool_block_every().unwrap_or_else(|| "—".to_string()), "", None,
                &["On average, at its hashrate now".to_string()]))
            @if let Some(service) = service {
                (kpi_card("Waiting for a block", fmt_count(waiting(service)), "", None,
                    &[format!("Largest fee {}", fmt_sats(largest_fee(service)))]))
            } @else if is_operator {
                (kpi_card("Waiting for a block", "—".to_string(), "", None,
                    &["This node is busy with a check".to_string()]))
            }
            @if let Some(notes) = notes {
                @if let Some(key) = &notes.relayer_key {
                    (kpi_card("Relayer key",
                        if relayer_key_trouble(notes).is_none() { "Ready" } else { "Not ready" }.to_string(), "", None,
                        &[format!("Misses left this week: {}", fmt_count(key.allowance_left))]))
                }
                @if let Some(relaying) = notes.relaying.as_ref().filter(|relaying| relaying.price_sats.is_some()) {
                    (kpi_card("Earned by announcing", fmt_sats(relaying.income_sats), "", None,
                        &[format!("{} of others mined since the start", count_of(relaying.paid_mined, "transaction"))]))
                }
            }
        }
    }
}

fn service_off() -> Html {
    html! {
        p {
            "This node does not take them: its out-of-band service is off. It runs on a Bitcoin Cash "
            "P2Pool node unless " code { "preset = \"off\"" } " is set under " code { "[out_of_band]" }
            ", or " code { "template_source" } " is " code { "\"rpc_light\"" } "."
        }
    }
}

/// The operator's form: the box, what came of the last button pressed, and
/// the ways to send.
fn form(view: &TransactionView) -> Html {
    let is_checked = matches!(
        view.outcome,
        Some(Outcome::Checked(_) | Outcome::BadSignature { .. })
    );
    html! {
        form.transaction-form method="post" action=(format!("{FORM}#{ANSWER_ID}")) {
            (paste_box(&view.filled.transactions, view.max_inputs))
            button #(ANSWER_ID) .btn-primary[!is_checked].outline[is_checked] type="submit" {
                @if is_checked { "Check it again" } @else { "Check it" }
            }
            @if let Some(outcome) = &view.outcome { (answer(view, outcome)) }
        }
    }
}

/// The box to paste transactions into, with `transactions` in it, on a node
/// that takes `max_inputs` inputs at once.
fn paste_box(transactions: &str, max_inputs: usize) -> Html {
    html! {
        label for="transactions" { "Your signed transaction, in hex" }
        textarea #transactions name="transactions" rows="6" spellcheck="false" autocomplete="off"
            autocapitalize="off" placeholder="0200000001…" required { (transactions) }
        p.form-note {
            "Several that belong together go in one after another, the parent first, up to "
            (MAX_PACKAGE_TRANSACTIONS) ". Each may have up to " (fmt_count(MAX_TRANSACTION_SIZE as u64))
            " bytes, and all of them together up to " (max_inputs) " inputs. Every other coin "
            "they spend must be in a block already."
        }
    }
}

/// What came of the last button pressed.
fn answer(view: &TransactionView, outcome: &Outcome) -> Html {
    match outcome {
        Outcome::Checked(checked) => checked_answer(view, checked),
        Outcome::BadSignature { checked, reason } => html! {
            (verdict("bad", "The signature does not count.", html! {
                (sentence(reason)) " Copy the line below into your wallet with the address that owns your shares, sign it, and paste the signature it gives."
            }))
            (checked_answer(view, checked))
        },
        Outcome::Sent { way, submitted } => sent_answer(view, *way, submitted),
        Outcome::Refused(refused) => refused_answer(refused),
        Outcome::Unpaid(unpaid) => visitor::unpaid_answer(unpaid),
        Outcome::Waits { id, reason } => verdict(
            "wait",
            "It waits for its turn.",
            html! {
                @if let Some(reason) = reason {
                    (sentence(reason)) " It is kept until then. "
                } @else {
                    "This node is still busy with others. "
                }
                (look_again(view, id)) " in a minute to see what became of it."
            },
        ),
        Outcome::Unknown => verdict(
            "wait",
            "This node does not know it.",
            html! {
                "It was not sent here, or too long ago: this node remembers what became of one for about "
                (OWN_NOTE_BLOCKS) " blocks, and nothing from before it was last started. A block explorer "
                "shows whether it is mined. If it is not, send it again."
            },
        ),
    }
}

/// A link that asks this node what became of the transaction `id`.
fn look_again(view: &TransactionView, id: &Txid) -> Html {
    let page = match view.reader {
        Reader::Operator { .. } => FORM,
        Reader::Visitor(_) => PAGE,
    };
    html! { a href=(format!("{page}?id={id}#{ANSWER_ID}")) { "Look again" } }
}

/// One line that says how it went, and what follows from it.
pub(super) fn verdict(class: &str, title: &str, text: Html) -> Html {
    html! {
        div class=(format!("verdict {class}")) role="status" { strong { (title) } " " (text) }
    }
}

fn checked_answer(view: &TransactionView, checked: &Checked) -> Html {
    let quote = &checked.quote;
    let missing = quote.bar.saturating_sub(quote.fee);
    html! {
        @if missing == 0 {
            (verdict("good", "It pays enough.", html! {
                @if let Some(every) = view.pool_block_every() {
                    "The pool finds a block about every " (every)
                    @if let Some(blocks) = view.pool_blocks_needed() {
                        ", and lately needed " (format!("{blocks:.1}")) " of them for one like this, on average. "
                    } @else {
                        ", and usually one of the next has it. "
                    }
                }
                "Nobody can promise when."
            }))
        } @else {
            (verdict("bad", "It pays too little.", html! {
                "It needs at least " (fmt_sats(missing)) " more. Give it a little on top, because the "
                "least moves with the time a check takes, sign it again and paste the new one."
            }))
        }
        div.stat-list {
            (stat("It pays", html! { (fmt_sats(quote.fee)) }))
            (stat("It must pay at least", html! { (fmt_sats(quote.bar)) }))
            (stat("Size", html! { (fmt_count(quote.size)) " bytes" }))
        }
        (ids(&quote.txids))
        @if missing == 0 {
            @if let Some(notes) = view.notes() {
                (ways(notes, checked, view))
            } @else {
                (verdict("wait", "This node is busy checking.", html! { "Check it again in a moment to send it." }))
            }
        }
    }
}

/// The ids of transactions, one below the other.
fn ids(txids: &[Txid]) -> Html {
    html! {
        p.form-note {
            "Transaction id"
            @for txid in txids { br; span.mono { (txid) } }
        }
    }
}

/// The ways to send what pays enough.
fn ways(notes: &NotesStatus, checked: &Checked, view: &TransactionView) -> Html {
    let swaps = notes.relayers.iter().any(|relayer| relayer.swaps);
    let claim = ticket_claim(checked);
    let network = view.network;
    let genesis = view.genesis;
    let can_sign = claim.is_some() && network.is_some() && genesis.is_some();
    let fast_line = claim
        .as_ref()
        .zip(network.zip(genesis))
        .map(|(claim, (network, genesis))| {
            voucher::ticket_text(network, genesis, Purpose::Note, claim)
        });
    let private_line =
        claim
            .as_ref()
            .zip(network.zip(genesis))
            .map(|(claim, (network, genesis))| {
                voucher::ticket_text(network, genesis, Purpose::Swap, claim)
            });
    html! {
        (way(Way::Private, "Send it privately", can_sign && swaps, html! {
            "Free. Sign this line in your wallet with the address that owns your shares; this node asks "
            "another miner to check it and announce it with their own relayer key. Only the miners this node asks "
            "learn that it came from you: one, and a few more only if the first decline."
            @if !swaps {
                (warning("No miner connected to this node does so right now. Try again later."))
            }
        }))
        @if let Some(line) = &private_line {
            (signature(Way::Private, line, &view.filled.private_signature, swaps))
        }
        (way(Way::Fast, "Send it fast", can_sign, html! {
            "Free. Sign this line in your wallet with the address that owns your shares; this node announces "
            "it at once with your signature, so every node of the pool sees which miner sent it."
        }))
        @if let Some(line) = &fast_line {
            (signature(Way::Fast, line, &view.filled.fast_signature, true))
        }
        @if claim.is_none() {
            (warning("This node has no template yet, so it cannot show a line to sign."))
        }
        p.form-note {
            "Both need shares that count in the last week behind the address you sign with. The signature "
            "moves no coins and is good for this transaction only. Sent is sent: you cannot take it back here. "
            "Only an ordinary payment that spends one of its coins stops it. " (lines_that_move_shares())
        }
        details open[!swaps || !can_sign] {
            summary { "Other ways" }
            (pay_a_miner(&notes.relayers, checked.pays_a_miner))
            (way(Way::Local, "Keep it on this node", true, html! {
                "Nobody else hears of it. It is mined when a miner of this node finds a block."
            }))
            (envelope(checked))
        }
    }
}

/// What sets the line of a ticket apart from one that moves shares, which the
/// same key signs in the same window (`docs/sharechain/signed-lines.md`).
fn lines_that_move_shares() -> Html {
    html! {
        "After the colon the line says " code { "my shares" } ". A line that says " code { "give" } ", "
        code { "lock" } ", " code { "claim" } " or " code { "take back" }
        " there can move your shares: no page needs one to send a transaction."
    }
}

/// The claim a wallet ticket signs for what `checked` found.
fn ticket_claim(checked: &Checked) -> Option<Claim> {
    let commit = checked.commit.as_ref()?;
    Some(Claim {
        id: checked.quote.id,
        fee: checked.quote.fee,
        size: u32::try_from(checked.quote.size).ok()?,
        expiry: commit.expiry,
    })
}

/// Why something does not work now.
fn warning(text: &str) -> Html {
    html! { " " span.badge-warn { (text) } }
}

/// What the form calls `way`.
fn form_name(way: Way) -> &'static str {
    match way {
        Way::Private => "private",
        Way::Fast => "fast",
        Way::Paid => "paid",
        Way::Envelope => "envelope",
        Way::Local => "local",
    }
}

/// A button that sends, and what it does, or why it cannot now.
fn way(way: Way, label: &str, is_open: bool, text: Html) -> Html {
    html! {
        div.way {
            button.btn-primary[way == Way::Private].outline[way != Way::Private] type="submit"
                name="way" value=(form_name(way)) disabled[!is_open] { (label) }
            p { (text) }
        }
    }
}

/// The `line` a wallet signs for `way`, the field for its signature, and the
/// buttons that ask a wallet for it.
fn signature(way: Way, line: &str, filled: &str, is_open: bool) -> Html {
    let field = format!("signature_{}", form_name(way));
    html! {
        p.form-note { "The line to sign" br; span.mono { (line) } }
        label for=(field) { "The signature" }
        input #(field) type="text" name=(field) autocomplete="off" autocapitalize="off"
            spellcheck="false" value=(filled);
        div.sign-with { (wallet_buttons(form_name(way), is_open)) }
    }
}

/// A button for each way to reach a wallet. `value` says what it is to sign.
fn wallet_buttons(value: &str, is_open: bool) -> Html {
    html! {
        button.outline type="submit" name="wizard" value=(value) disabled[!is_open] { "Sign with WizardConnect" }
        button.outline type="submit" name="walletconnect" value=(value) disabled[!is_open] { "Sign with WalletConnect" }
        button.outline type="submit" name="cashconnect" value=(value) disabled[!is_open] { "Sign with CashConnect" }
    }
}

/// Why this node's relayer key announces nothing for others now; `None` when
/// it does.
fn relayer_key_trouble(notes: &NotesStatus) -> Option<String> {
    let Some(key) = &notes.relayer_key else {
        return Some(
            "This node has none. It is optional: relaying for other miners needs a dedicated relayer key in relayer_key_path, never your wallet key. Sending from this node uses your wallet signature instead."
                .to_string(),
        );
    };
    if !notes.work_counted {
        return Some(
            "This node still counts the shares of the last week. Try again in a few minutes."
                .to_string(),
        );
    }
    if key.worth == 0 {
        return Some(
            "Yours has no share that counts now. One counts from about 17 minutes after it was found, for a week. A Bitaxe finds one in about a day."
                .to_string(),
        );
    }
    if let Some(seconds) = key.paused_seconds {
        return Some(format!(
            "Yours announced something untrue and is paused for {}.",
            fmt_duration(seconds)
        ));
    }
    (key.allowance_left == 0).then(|| {
        "Yours has no misses left this week. Finding shares brings new ones, and a miss is forgotten after a week."
            .to_string()
    })
}

/// The miners who announce for money.
fn pay_a_miner(relayers: &[RelayerStatus], is_paid: bool) -> Html {
    let priced: Vec<(&str, u64)> = relayers
        .iter()
        .filter_map(|relayer| Some((relayer.address.as_deref()?, relayer.price_sats?)))
        .collect();
    html! {
        (way(Way::Paid, "Send it to the miner it pays", is_paid, html! {
            "Another miner announces it for a price, which it pays in an output of its own. It needs no "
            "mining key."
            @if priced.is_empty() {
                (warning("No miner connected to this node does so right now."))
            } @else if !is_paid {
                (warning("It pays none of these yet. Add the output and sign it again."))
            }
        }))
        @if !priced.is_empty() {
            div.table-x {
                table.table.stacked {
                    thead { tr { th { "Price" } th { "Pay it to" } } }
                    tbody {
                        @for (address, sats) in priced {
                            tr {
                                td { (fmt_sats(sats)) }
                                td.mono.whole-hash data-label="Pay it to" { (address) }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// How anyone can announce it on chain, and the button for afterwards.
fn envelope(checked: &Checked) -> Html {
    let quote = &checked.quote;
    let missing = quote.envelope_bar.saturating_sub(quote.fee);
    let costs_more = quote.envelope_burn + quote.envelope_bar.saturating_sub(quote.bar);
    let commit = checked.commit.filter(|_| missing == 0);
    html! {
        (way(Way::Envelope, "Its envelope is mined", commit.is_some(), html! {
            "For anyone, without a mining key. A small transaction that you send first names this one and "
            "burns at least " (fmt_sats(quote.envelope_burn)) ". Once a block has that one, press the "
            "button before the next block comes. In all it costs at least " (fmt_sats(costs_more))
            " more than with a mining key."
            @if missing > 0 {
                (warning(&format!("This way it must pay at least {}.", fmt_sats(quote.envelope_bar))))
            }
        }))
        @if let Some(commit) = commit { (commit_script(&commit, quote.envelope_burn)) }
    }
}

/// The output an envelope begins with: it says `commit` and burns at least
/// `burn` satoshis.
fn commit_script(commit: &Note, burn: u64) -> Html {
    html! {
        p.form-note {
            "The first output of that small transaction holds at least " (fmt_sats(burn))
            " and has this script, good until block " (commit.expiry) ":"
            br;
            span.mono { (hex::encode(commit.script())) }
            br;
            "Pay it from coins that did not come from mining, or it tells who you are."
        }
    }
}

/// What becomes of a transaction that no other node has.
const ONLY_HERE: &str = "It is mined when a miner of this node finds a block. If the node restarts \
                         before that, send it again.";

fn sent_answer(view: &TransactionView, way: Option<Way>, submitted: &Submitted) -> Html {
    let Accepted {
        id, txids, placed, ..
    } = &submitted.accepted;
    let (class, title, text) = match (placed, &submitted.not_announced) {
        (Placed::WithRelayer, _) => (
            "good",
            "On its way through another miner.",
            html! {
                "That miner's node checks it and then announces it to the pool. How far it is stands below. "
                a href=(FORM) { "Look again" } " in a minute."
            },
        ),
        (Placed::Waiting, _) => (
            "wait",
            "It waits for room.",
            html! {
                "When it came, this node was full of transactions that pay more for each byte. It goes in "
                "as soon as there is room."
                @if way != Some(Way::Local) { " " (look_again(view, id)) " later." }
            },
        ),
        (Placed::Held, Some(reason)) => (
            "wait",
            "Only this node has it.",
            html! {
                "The pool was not told. " (sentence(reason)) " " (ONLY_HERE)
            },
        ),
        (Placed::Held, None) if way == Some(Way::Local) => {
            ("good", "This node keeps it.", html! { (ONLY_HERE) })
        }
        (Placed::Held, None) if view.is_alone() => (
            "wait",
            "Only this node has it for now.",
            html! {
                "No other node of the pool is connected. They hear of it once they are. "
                (look_again(view, id)) " later."
            },
        ),
        (Placed::Held, None) => (
            "good",
            "The pool has it.",
            html! {
                "Whoever finds the pool's next block can mine it."
                @if let Some(every) = view.pool_block_every() {
                    " The pool finds one about every " (every) "."
                }
                " " (look_again(view, id)) " later to see whether it is mined."
            },
        ),
    };
    html! {
        (verdict(class, title, text))
        (ids(txids))
    }
}

/// A reason as a sentence of its own.
pub(super) fn sentence(reason: &str) -> String {
    let mut letters = reason.chars();
    let first = letters.next().map(|letter| letter.to_ascii_uppercase());
    let end = if reason.ends_with('.') { "" } else { "." };
    first
        .into_iter()
        .chain(letters)
        .chain(end.chars())
        .collect()
}

fn refused_answer(refused: &Refused) -> Html {
    let (class, title, text) = match refused {
        Refused::NotAPayload(reason) => (
            "bad",
            "This is not a transaction to mine.",
            html! { (sentence(reason)) " Paste signed transactions as your wallet prints them in hex." },
        ),
        Refused::Held(reason) => (
            "wait",
            "This node has it, or another that spends the same coin.",
            html! { (sentence(reason)) " The first one stays." },
        ),
        Refused::Rules(reason) => (
            "bad",
            "This node does not take it.",
            html! { (sentence(reason)) },
        ),
        Refused::LostRace(reason) => (
            "bad",
            "One of its coins is spent.",
            html! { (sentence(reason)) },
        ),
        Refused::Invalid(reason) => (
            "bad",
            "The network would reject it.",
            html! { (sentence(reason)) },
        ),
        Refused::FalseClaim(reason) => (
            "bad",
            "What announced it does not match it.",
            html! { (sentence(reason)) },
        ),
        Refused::AlreadyPublic {
            mined_at: Some(height),
            ..
        } => (
            "good",
            "It is mined.",
            html! { "It is in block " (height) "." },
        ),
        Refused::AlreadyPublic { .. } => (
            "good",
            "It needs no help.",
            html! { "The network has it, and any miner can take it." },
        ),
        Refused::UnderBar { fee, bar } => (
            "bad",
            "It pays too little.",
            html! {
                "It pays " (fmt_sats(*fee)) " and must pay at least " (fmt_sats(*bar)) ". Give it a little on "
                "top, because the least moves with the time a check takes, and sign it again."
            },
        ),
        Refused::Envelope(reason) => (
            "wait",
            "Its envelope does not count.",
            html! { (sentence(reason)) },
        ),
        Refused::Unpaid(reason) => (
            "wait",
            "Nothing answers for it.",
            html! { (sentence(reason)) },
        ),
        Refused::NoVerdict { reason, kept: true } => (
            "wait",
            "It is not checked yet.",
            html! { (sentence(reason)) " This node keeps it and checks it again by itself." },
        ),
        Refused::NoVerdict {
            reason,
            kept: false,
        } => (
            "wait",
            "It is not checked yet.",
            html! { (sentence(reason)) " Try again in a minute." },
        ),
        Refused::NotRelayed(reason) => (
            "wait",
            "Nobody announces it now.",
            html! { (sentence(reason)) " Try again later, or send it another way." },
        ),
    };
    verdict(class, title, text)
}

/// The transactions other miners are to announce for this node.
fn sent_through_others(errands: &[ErrandStatus]) -> Html {
    html! {
        @if !errands.is_empty() {
            div.panel {
                h2 { "Sent through other miners" }
                div.table-x {
                    table.table.stacked {
                        thead { tr { th { "Transaction" } th.how-far { "How far it is" } th { "Fee" } th { "Size" } } }
                        tbody {
                            @for errand in errands {
                                tr {
                                    td.mono.short-hash title=(errand.id) { (short(&errand.id.to_string())) }
                                    td { (how_far(errand)) }
                                    td data-label="Fee" { (errand.fee.map_or_else(|| "—".to_string(), fmt_sats)) }
                                    td data-label="Size" { (fmt_count(errand.size)) " bytes" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn how_far(errand: &ErrandStatus) -> String {
    match &errand.state {
        ErrandState::Quoting => "This node checks it".to_string(),
        ErrandState::Waiting if errand.told.is_empty() => {
            "Waits for a miner to ask, or for the next block".to_string()
        }
        ErrandState::Waiting => format!(
            "Waits for another miner to ask, or for the next block. Asked so far: {}",
            errand.told.len()
        ),
        ErrandState::Asked { .. } => "Another miner checks it".to_string(),
        ErrandState::Announced { expiry } => format!("The pool has it, until block {expiry}"),
        ErrandState::Stopped { reason } => format!("Stopped: {reason}"),
    }
}

fn mined_by_the_pool(income: &PoolIncome) -> Html {
    html! {
        @if !income.latest.is_empty() {
            div.panel {
                h2 { "Mined by the pool " span.panel-note { "newest first" } }
                div.table-x {
                    table.table.stacked {
                        thead { tr { th { "Transaction" } th { "Block" } th { "Extra fee" } th { "Size" } th { "Pool blocks it took" } } }
                        tbody {
                            @for earned in &income.latest {
                                tr {
                                    td.mono.short-hash title=(earned.mined.id) { (short(&earned.mined.id.to_string())) }
                                    td data-label="Block" { a href=(block_href(&earned.mined.block.to_string())) { (earned.mined.mined_at) } }
                                    td data-label="Extra fee" { (fmt_sats(earned.mined.fee)) }
                                    td data-label="Size" { (fmt_count(earned.mined.size)) " bytes" }
                                    td data-label="Pool blocks it took" { (fmt_count(earned.pool_blocks)) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn question(question: &str, answer: Html) -> Html {
    html! { details { summary { (question) } p { (answer) } } }
}

fn questions(view: &TransactionView) -> Html {
    html! {
        div.panel.questions {
            h2 { "Questions" }
            (question("What is this for?", html! {
                "For transactions that follow every rule of Bitcoin Cash and still get stuck, because nodes "
                "by default do not pass them on: large contracts and batches, much data, very small outputs. "
                "An ordinary transaction does not need this page. Send it from your wallet."
            }))
            (question("What does it cost?", html! {
                "The transaction's own fee, and nothing else if you mine. It has to cover what a larger block, "
                "or one that takes longer to check, can cost the pool, so it is more than an ordinary fee. The "
                "pool shares it among its miners like any other."
            }))
            (question("When is it mined?", html! {
                "When the pool finds a block"
                @if let Some(every) = view.pool_block_every() { ", about every " (every) " now" }
                ". Usually the next one has it. A higher fee puts it ahead when a block is full; it does not "
                "make the pool find one sooner."
            }))
            (question("Can it be taken back or replaced?", html! {
                "Not here, and no fee buys that. If an ordinary payment spends one of its coins first, that "
                "payment wins and this transaction is dropped, so a shop that takes payments at once stays "
                "safe. This is always on; there is no setting for it."
            }))
            @match &view.reader {
                Reader::Operator { is_public } => {
                    (operators_questions())
                    @if let Some(notes) = view.notes().filter(|_| *is_public) { (visitors_here(notes)) }
                }
                Reader::Visitor(_) => (visitor::questions()),
            }
        }
    }
}

fn operators_questions() -> Html {
    html! {
        (question("Who sees it before it is mined?", html! {
            "Every node of the pool, and anyone can run one. Sent privately, only the miners this node asks "
            "learn that it came from you. The coins it spends still show whose they are."
        }))
        (question("I do not mine. Can I use this?", html! {
            "Yes. Pay a miner who announces it, or put it in an envelope: both are under \"Other ways\" "
            "once it is checked. If you send these more than now and then, a small miner such as a Bitaxe "
            "on your own node is the better deal: sending is free then. " a href=(GUIDE) { "The numbers" } "."
        }))
    }
}

/// What the operator of a public node wants to know of its visitors, by what
/// `notes` say this node announces for others.
fn visitors_here(notes: &NotesStatus) -> Html {
    let relaying = notes.relaying.as_ref();
    let swaps = relaying.is_some_and(|relaying| relaying.swaps);
    let price = relaying.and_then(|relaying| relaying.price_sats);
    question(
        "What can visitors of this node send?",
        html! {
            "This page is public, so anyone can send from it, without your login. "
            @if swaps {
                "Someone who mines in the pool sends for free, with a signature from the wallet that owns the "
                "shares. "
            }
            @if let Some(price) = price {
                "Someone who does not mine pays you " (fmt_sats(price)) ". "
            } @else {
                "Someone who does not mine needs an envelope, unless you set a price: " code { "relay_price" }
                " and " code { "relay_address" } " under " code { "[out_of_band]" } ", beside "
                code { "relayer_key_path" } ". "
            }
            @if relaying.is_some() {
                "Your relayer key announces what they send, and what fails uses up its misses: at most half of "
                "them in a week. " code { "relay_swap = false" } " stops the free way."
            }
        },
    )
}

#[cfg(test)]
pub(crate) mod tests;
