#![allow(clippy::too_many_arguments, clippy::type_complexity)]
pub mod activity;
pub mod admin;
pub mod app;
pub mod auth;
pub mod cloud;
pub mod code_tools;
pub mod coder;
pub mod connect;
pub mod console;
pub mod copilot;
pub mod devin;
pub mod error;
pub mod files;
pub mod forge;
pub mod jobs;
pub mod kg;
pub mod mcp_compat;
pub mod memory_links;
pub mod menus;
pub mod my_work;
pub mod oauth;
pub mod pages;
pub mod paging;
pub mod pantry;
pub mod pass;
pub mod procs;
pub mod question_links;
pub mod questions;
pub mod repos;
pub mod rest;
pub mod restaurant;
pub mod reviews;
pub mod roles;
pub mod service;
pub mod sessions;
pub mod state;
pub mod stations;
pub mod stream;
pub mod usage;
pub mod views;
pub mod web;
pub mod what_now;
pub mod workers;

pub mod schema {
    use cratestack::include_server_schema;
    include_server_schema!("schema/corntchap.cstack", db = Postgres);
}
