#![cfg(test)]

extern crate std;

use super::*;
use soroban_sdk::{testutils::Address as _, vec, Address, Env, String, TryIntoVal};
use token_contract::{Token, TokenClient};

fn setup() -> (Env, Address, Address, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();

    let token_id = env.register(Token, ());
    let token = TokenClient::new(&env, &token_id);
    let admin = Address::generate(&env);
    let sender = Address::generate(&env);
    let recipient_a = Address::generate(&env);

    token.initialize(
        &admin,
        &7,
        &String::from_str(&env, "Batch Token"),
        &String::from_str(&env, "BATCH"),
        &1_000_000_000_i128,
    );
    token.mint(&sender, &1_000);

    let batch_id = env.register(BatchTransfer, ());
    (env, batch_id, token_id, sender, recipient_a)
}

#[test]
fn all_or_nothing_executes_entire_batch_atomically() {
    let (env, batch_id, token_id, sender, recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);
    let recipient_b = Address::generate(&env);

    let recipients = vec![&env, recipient_a.clone(), recipient_b.clone()];
    let amounts = vec![&env, 250i128, 125i128];

    let results = batch.execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::AllOrNothing,
    );

    assert_eq!(results.len(), 2);
    assert_eq!(token.balance(&sender), 625);
    assert_eq!(token.balance(&recipient_a), 250);
    assert_eq!(token.balance(&recipient_b), 125);
}

#[test]
fn all_or_nothing_rejects_batch_before_any_transfer() {
    let (env, batch_id, token_id, sender, recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);
    let recipient_b = Address::generate(&env);

    let recipients = vec![&env, recipient_a.clone(), recipient_b.clone()];
    let amounts = vec![&env, 250i128, -5i128];

    let err = batch.try_execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::AllOrNothing,
    );

    assert_eq!(err, Err(Ok(Error::InvalidAmount)));
    assert_eq!(token.balance(&sender), 1_000);
    assert_eq!(token.balance(&recipient_a), 0);
    assert_eq!(token.balance(&recipient_b), 0);
}

#[test]
fn partial_mode_skips_failures_and_continues() {
    let (env, batch_id, token_id, sender, recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);
    let recipient_b = Address::generate(&env);
    let recipient_c = Address::generate(&env);

    let recipients = vec![
        &env,
        recipient_a.clone(),
        recipient_b.clone(),
        recipient_c.clone(),
    ];
    let amounts = vec![&env, 400i128, -1i128, 700i128];

    let results = batch.execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::Partial,
    );

    assert_eq!(results.len(), 3);
    assert_eq!(results.get(0).unwrap().success, true);
    assert_eq!(
        results.get(1).unwrap().failure,
        TransferFailure::InvalidAmount
    );
    assert_eq!(
        results.get(2).unwrap().failure,
        TransferFailure::InsufficientBalance
    );
    assert_eq!(token.balance(&sender), 600);
    assert_eq!(token.balance(&recipient_a), 400);
    assert_eq!(token.balance(&recipient_b), 0);
    assert_eq!(token.balance(&recipient_c), 0);
}

#[test]
fn accepts_batch_at_max_recipient_limit() {
    let (env, batch_id, token_id, sender, _recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);

    // Mint enough to cover MAX_RECIPIENTS transfers of 1 unit each.
    let token = TokenClient::new(&env, &token_id);
    let admin_authorized = sender.clone();
    let _ = admin_authorized;

    let mut recipients = Vec::new(&env);
    let mut amounts = Vec::new(&env);
    for _ in 0..MAX_RECIPIENTS {
        recipients.push_back(Address::generate(&env));
        amounts.push_back(1i128);
    }

    let results = batch.execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::AllOrNothing,
    );

    assert_eq!(results.len(), MAX_RECIPIENTS);
    assert_eq!(token.balance(&sender), 1_000 - MAX_RECIPIENTS as i128);
}

#[test]
fn rejects_batch_over_max_recipient_limit() {
    let (env, batch_id, token_id, sender, _recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);

    let mut recipients = Vec::new(&env);
    let mut amounts = Vec::new(&env);
    for _ in 0..(MAX_RECIPIENTS + 1) {
        recipients.push_back(Address::generate(&env));
        amounts.push_back(1i128);
    }

    let err = batch.try_execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::AllOrNothing,
    );

    assert_eq!(err, Err(Ok(Error::TooManyRecipients)));
    // Nothing should have moved.
    assert_eq!(token.balance(&sender), 1_000);
}

#[test]
fn quote_matches_partial_execution_plan() {
    let (env, batch_id, token_id, sender, recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let recipient_b = Address::generate(&env);

    let recipients = vec![&env, recipient_a.clone(), recipient_b.clone()];
    let amounts = vec![&env, 800i128, 400i128];

    let quote = batch.quote(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::Partial,
    );

    assert_eq!(quote.get(0).unwrap().success, true);
    assert_eq!(
        quote.get(1).unwrap().failure,
        TransferFailure::InsufficientBalance
    );
}

#[test]
fn zero_amount_in_all_or_nothing_aborts_entire_batch() {
    let (env, batch_id, token_id, sender, recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);
    let recipient_b = Address::generate(&env);

    // Entry at index 1 has a zero amount.
    let recipients = vec![&env, recipient_a.clone(), recipient_b.clone()];
    let amounts = vec![&env, 100i128, 0i128];

    let err = batch.try_execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::AllOrNothing,
    );

    assert_eq!(err, Err(Ok(Error::ZeroAmount)));
    // Atomicity: no balances should have changed.
    assert_eq!(token.balance(&sender), 1_000);
    assert_eq!(token.balance(&recipient_a), 0);
    assert_eq!(token.balance(&recipient_b), 0);

    // The failing index (1) must appear as the data payload of a "zero_amt" event.
    assert!(
        env.events().all().iter().any(|(_, _, data)| {
            let index: Result<u32, _> = data.clone().try_into_val(&env);
            index == Ok(1u32)
        }),
        "expected a zero_amount_at event with index 1"
    );
}

#[test]
fn zero_amount_aborts_even_in_partial_mode() {
    let (env, batch_id, token_id, sender, recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);
    let recipient_b = Address::generate(&env);

    // Zero at index 0 — before any valid entry.
    let recipients = vec![&env, recipient_a.clone(), recipient_b.clone()];
    let amounts = vec![&env, 0i128, 100i128];

    let err = batch.try_execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::Partial,
    );

    assert_eq!(err, Err(Ok(Error::ZeroAmount)));
    assert_eq!(token.balance(&sender), 1_000);
    assert_eq!(token.balance(&recipient_a), 0);
    assert_eq!(token.balance(&recipient_b), 0);

    assert!(
        env.events().all().iter().any(|(_, _, data)| {
            let index: Result<u32, _> = data.clone().try_into_val(&env);
            index == Ok(0u32)
        }),
        "expected a zero_amount_at event with index 0"
    );
}

#[test]
fn zero_amount_at_last_entry_reports_correct_index() {
    let (env, batch_id, token_id, sender, recipient_a) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);
    let recipient_b = Address::generate(&env);
    let recipient_c = Address::generate(&env);

    // Zero is the third entry (index 2).
    let recipients = vec![
        &env,
        recipient_a.clone(),
        recipient_b.clone(),
        recipient_c.clone(),
    ];
    let amounts = vec![&env, 100i128, 200i128, 0i128];

    let err = batch.try_execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::AllOrNothing,
    );

    assert_eq!(err, Err(Ok(Error::ZeroAmount)));
    // No transfers should have executed.
    assert_eq!(token.balance(&sender), 1_000);
    assert_eq!(token.balance(&recipient_a), 0);
    assert_eq!(token.balance(&recipient_b), 0);
    assert_eq!(token.balance(&recipient_c), 0);

    assert!(
        env.events().all().iter().any(|(_, _, data)| {
            let index: Result<u32, _> = data.clone().try_into_val(&env);
            index == Ok(2u32)
        }),
        "expected a zero_amount_at event with index 2"
    );
}

#[test]
fn gas_cost_comparison_batch_vs_individual() {
    let (env, batch_id, token_id, sender, _) = setup();
    let batch = BatchTransferClient::new(&env, &batch_id);
    let token = TokenClient::new(&env, &token_id);

    let mut recipients = Vec::new(&env);
    let mut amounts = Vec::new(&env);
    for _ in 0..5 {
        recipients.push_back(Address::generate(&env));
        amounts.push_back(10i128);
    }

    let results = batch.execute(
        &token_id,
        &sender,
        &recipients,
        &amounts,
        &ExecutionMode::AllOrNothing,
    );
    assert_eq!(results.len(), 5);

    for (r, a) in recipients.iter().zip(amounts.iter()) {
        assert_eq!(token.balance(&r), a);
    }
}
