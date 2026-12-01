mod client;
mod error;
mod model;
mod output;
mod pager;
mod parse;
mod query;

use std::io::ErrorKind;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use client::Client;
use error::Error;
use model::{Ad, Category, Listing, Nested, Site, Sort};
use output::{Format, Output};
use query::Query;

/// Search and read bazos.sk / bazos.cz classified ads. Output is JSON by default; errors go to stderr as JSON.
#[derive(Parser)]
#[command(name = "bazos", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    global: GlobalOpts,
}

#[derive(Args)]
struct GlobalOpts {
    /// Output format
    #[arg(long, short = 'f', value_enum, default_value_t = Format::Json, global = true)]
    format: Format,
    /// Comma-separated item fields to keep in json/jsonl output, e.g. `id,url,title,price.amount`
    #[arg(long, value_delimiter = ',', global = true)]
    fields: Vec<String>,
    /// Minimum delay between HTTP requests in milliseconds
    #[arg(long, default_value_t = 300, global = true)]
    delay_ms: u64,
    /// Per-request timeout in seconds
    #[arg(long, default_value_t = 30, global = true)]
    timeout: u64,
}

#[derive(Subcommand)]
enum Command {
    /// Search ads with every filter bazos supports
    Search(SearchArgs),
    /// Fetch and parse one or more ads by URL (as returned in search results)
    Ad {
        #[arg(required = true)]
        urls: Vec<String>,
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
    },
    /// List top-level categories, or subcategories of one category
    Categories {
        /// Category slug (e.g. `mobil`, `auto`); omit to list top-level categories
        category: Option<String>,
        #[arg(long, short = 's', value_enum, default_value_t = Site::Sk)]
        site: Site,
    },
}

#[derive(Args)]
struct SearchArgs {
    /// Search text (hledat)
    query: Option<String>,
    #[arg(long, short = 's', value_enum, default_value_t = Site::Sk)]
    site: Site,
    /// Category slug (rubrika), e.g. `mobil`, `auto`, `reality`; see `bazos categories`
    #[arg(long, short = 'c')]
    category: Option<String>,
    /// Subcategory slug within --category, e.g. `apple`; see `bazos categories <category>`
    #[arg(long)]
    subcategory: Option<String>,
    /// Postal code or place name (hlokalita), e.g. `81101` or `Žilina`
    #[arg(long, short = 'l')]
    location: Option<String>,
    /// Radius around --location in km (humkreis)
    #[arg(long, short = 'r')]
    radius: Option<u32>,
    /// Minimum price in site currency (cenaod)
    #[arg(long)]
    price_min: Option<u64>,
    /// Maximum price in site currency (cenado)
    #[arg(long)]
    price_max: Option<u64>,
    #[arg(long, short = 'o', value_enum, default_value_t = Sort::Newest)]
    sort: Sort,
    /// Maximum number of listings to return (fetches as many result pages as needed)
    #[arg(long, short = 'n', default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..))]
    limit: u64,
    /// Number of listings to skip
    #[arg(long, default_value_t = 0)]
    offset: u64,
    /// Drop paid TOP-promoted listings (bazos injects them regardless of query relevance)
    #[arg(long)]
    no_top: bool,
    /// Also fetch every listing's detail page (full description, images, seller, coordinates)
    #[arg(long)]
    details: bool,
    /// Parallel detail-page fetches when --details is set
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
}

#[derive(Serialize)]
struct ErrorOut<'a> {
    error: &'a str,
    message: String,
}

fn known_fields(command: &Command) -> (Vec<&'static str>, Nested) {
    match command {
        Command::Search(a) if a.details => {
            let mut fields = Listing::FIELDS.to_vec();
            fields.extend(Ad::FIELDS.iter().filter(|f| !Listing::FIELDS.contains(f)));
            (fields, Ad::NESTED)
        }
        Command::Search(_) => (Listing::FIELDS.to_vec(), Listing::NESTED),
        Command::Ad { .. } => (Ad::FIELDS.to_vec(), Ad::NESTED),
        Command::Categories { .. } => (Category::FIELDS.to_vec(), Category::NESTED),
    }
}

async fn run(cli: Cli) -> Result<(), Error> {
    let g = cli.global;
    let (known, nested) = known_fields(&cli.command);
    let out = Output::new(g.format, g.fields, &known, nested)?;
    let client = Client::new(Duration::from_secs(g.timeout), Duration::from_millis(g.delay_ms));

    match cli.command {
        Command::Search(a) => {
            let q = Query {
                site: a.site,
                text: a.query,
                category: a.category,
                subcategory: a.subcategory,
                location: a.location,
                radius_km: a.radius,
                price_min: a.price_min,
                price_max: a.price_max,
                sort: a.sort,
            };
            let mut result = client.search(&q, a.offset, a.limit, a.no_top).await?;
            if a.details {
                let urls = result.listings.iter().map(|l| l.url.clone()).collect();
                result.details = Some(client.ads(urls, a.concurrency).await?);
            }
            out.search(&result)
        }
        Command::Ad { urls, concurrency } => out.ads(&client.ads(urls, concurrency).await?),
        Command::Categories { category, site } => {
            let categories = match &category {
                None => client.categories(site).await?,
                Some(c) => client.subcategories(site, c).await?,
            };
            out.categories(&categories)
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        // The reader closed the pipe (`bazos … | head`): it has what it wanted.
        Err(Error::Output(e)) if e.kind() == ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            let mut message = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(s) = src {
                message.push_str(&format!(": {s}"));
                src = s.source();
            }
            let out = ErrorOut { error: e.code(), message };
            eprintln!("{}", serde_json::to_string(&out).unwrap());
            ExitCode::from(e.exit_code() as u8)
        }
    }
}
