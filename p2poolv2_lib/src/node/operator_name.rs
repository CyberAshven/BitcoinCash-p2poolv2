// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The operator name of this node's coinbase tag when `pool_signature`
//! names none (`docs/stratum.md`, "The coinbase tag").
//!
//! The operator line names the pool an explorer attributes a block to. The
//! config sets it with `pool_signature`, but unset, blank or the old default
//! `P2Poolv2` named no operator, so the line was `Unknown` and every such
//! pool looked the same. This module makes a name the first time one is
//! needed and keeps it in a file beside the store
//! (`NetworkConfig::operator_name_file`), so the tag carries the same
//! operator across restarts. A `pool_signature` that names an operator wins
//! and the file is left alone; removing it later brings the generated name
//! back. `pool_signature = "Unknown"` keeps the line `Unknown`, byte for
//! byte the line of a node that names no operator, and writes no file.
//!
//! Only a Bitcoin Cash node generates a name. On the Bitcoin chain the
//! operator line stays what `pool_signature` says.
//!
//! A name is two words joined, `GoldenHarbor`, picked at random from word
//! lists of five hundred words each. The lists hold ASCII letters and short
//! words only, so a generated name passes the coinbase name rules within
//! [`MIN_OPERATOR_ROOM`] by construction: it is one word shorter than
//! [`ADDRESS_LIKE_WORD_LENGTH`], so it never reads as an address, and it is
//! never cut and never left out of the tag. What lands in the file is
//! checked again on every start, and a file that does not hold a usable
//! name holds a new one.

use crate::config::Chain;
use crate::config::coinbase_tag::{
    ADDRESS_LIKE_WORD_LENGTH, COINBASE_TAG_MARKER, MIN_OPERATOR_ROOM, UNKNOWN_OPERATOR,
    check_coinbase_name, trim_name,
};
use bitcoin::secp256k1::rand::{Rng, thread_rng};
use std::fs;
use std::io::Write;
use std::path::Path;
use tracing::{info, warn};

/// The longest word of the adjective list.
const MAX_ADJECTIVE_LENGTH: usize = 10;

/// The longest word of the noun list, one letter shorter than the longest
/// adjective so that the two joined stay below the address guard.
const MAX_NOUN_LENGTH: usize = 9;

/// A generated name is one word of letters only. A word of
/// [`ADDRESS_LIKE_WORD_LENGTH`] characters or more made only of base58
/// characters reads as an address and is left out of the tag, so the
/// longest adjective and the longest noun joined stay below it.
const _: () = assert!(MAX_ADJECTIVE_LENGTH + MAX_NOUN_LENGTH < ADDRESS_LIKE_WORD_LENGTH);

/// The longest name fits the guaranteed operator room without ever being
/// cut.
const _: () = assert!(MAX_ADJECTIVE_LENGTH + MAX_NOUN_LENGTH <= MIN_OPERATOR_ROOM);

/// The number of words each list holds, so the name space a pick draws
/// from is the size the collision odds are figured from.
const WORD_LIST_LENGTH: usize = 500;

/// The words the first half of a generated name is taken from.
const ADJECTIVES: &str = "Able Acute Adroit Agile Alert Amber Ample Ancient Angled \
    Antic Apt Arctic Ardent Argent Arid Artful Ashen Ashy Astral Astute Atomic \
    Audacious Austere Avid Azure Balmy Beloved Blazing Blithe Blue Blunt Blustery \
    Bold Bonny Booming Boundless Bountiful Brave Breezy Bright Brilliant Brisk \
    Broad Bronze Bubbly Bucolic Buoyant Burnished Bustling Calm Candid Capable \
    Cerulean Chalky Charming Cheerful Chilled Chilly Chirpy Chivalrous Civil Classy \
    Clean Clear Clever Cloudless Cloudy Coastal Coherent Comely Compact Composed \
    Concise Confident Cool Coral Cordial Cosmic Courteous Cozy Craggy Crimson Crisp \
    Cryptic Curious Curved Dainty Damp Dapper Daring Dashing Dauntless Dazzling \
    Debonair Deep Deft Delicate Dense Dewy Dignified Diligent Dimpled Discreet \
    Distant Docile Downy Dreamy Droll Dry Dusky Dynamic Eager Earnest Earthy East \
    Easy Ebullient Elastic Elated Elegant Elfin Elite Eloquent Emerald Enchanted \
    Endless Engaging Enticing Equal Eternal Ethereal Ethical Even Evergreen \
    Exacting Exemplary Exquisite Fabled Fair Faithful Fallow Fancy Fastidious Fawn \
    Fearless Felicitous Feline Fervent Fervid Festive Fierce Fiery Fine Firm \
    Flawless Fleecy Fleet Flexible Flowery Fluent Fluffy Foamy Foggy Folksy Fond \
    Formal Fortunate Fresh Friendly Frisky Frosty Fruitful Full Funny Fuzzy Gallant \
    Genial Gentle Gifted Gilded Giving Glacial Glad Glassy Gleaming Gleeful \
    Glinting Glorious Glossy Glowing Golden Graceful Gracious Grand Grassy Grateful \
    Great Green Gregarious Grizzled Groovy Guileless Halcyon Happy Hardy Harmonious \
    Hazy Healthy Hearty Heavenly Heroic Homespun Honest Honeyed Hopeful Hospitable \
    Humble Humorous Hushed Husky Icy Ideal Idyllic Impish Imposing Incisive Indigo \
    Inland Inner Innocent Intense Inventive Inviting Jagged Jaunty Jolly Jovial \
    Joyful Joyous Judicious Jumpy Just Keen Kind Kindly Kinetic Knightly Knotty \
    Large Leafy Light Lilac Limber Linear Lively Lofty Long Loose Loquacious Loving \
    Loyal Lucid Lucky Luminous Lunar Lush Lustrous Lyrical Magical Majestic Mellow \
    Melodic Merry Mighty Mild Mindful Minty Mirthful Misty Modern Modest Mossy \
    Motley Mottled Musical Myriad Mystic Natural Neat New Nifty Nimble Noble Normal \
    Northern Oaken Observant Oceanic Old Open Optimistic Orderly Ordinary Organic \
    Ornate Palatial Palpable Pastel Peaceful Pearly Pensive Peppy Perky Pink Placid \
    Playful Pleasant Plucky Plush Poised Polar Polished Polite Powdery Precise \
    Pretty Prim Pristine Proud Prudent Punctual Purplish Quaint Quick Quiet Quirky \
    Radiant Rapid Ready Receptive Redolent Reflective Regal Relaxed Reliable \
    Renowned Resolute Restful Reticent Rich Rigid Ripe Rippling Robust Rocky Rosy \
    Round Royal Ruddy Rugged Rustic Safe Salient Salty Sandy Sane Savvy Scarlet \
    Scrupulous Sedate Sensible Serene Sharp Shimmering Shiny Silent Silken Silver \
    Silvery Simple Sincere Skilled Sleek Slow Small Smooth Snappy Snowy Snug \
    Sociable Soft Solar Solemn Solid Solitary Sonorous Soothing Spacious Sparkling \
    Spicy Sprightly Spry Stable Stalwart Starry Stately Staunch Steadfast Steady \
    Stellar Sterling Stoic Stormy Stout Strong Studious Sturdy Suave Sublime Sunlit \
    Sunny Superb Sweet Swift Taciturn Tactful Talented Tame Tawny Tenacious Tender \
    Thorough Thoughtful Thrifty Thriving Tidy Tiny Tireless Tolerant Tousled \
    Towering Tranquil Tremendous Trim Triumphant Tropical True Twinkling Ultra \
    Unassuming Unbroken Unerring Uniform Unique Unruffled Upbeat Upright Urban \
    Urbane Valiant Vast Velvet Velvety Verdant Vernal Versatile Vibrant Vigilant \
    Vigorous Vintage Virtuous Vital Vivid Volcanic Voracious Warm Watchful Wavy \
    Wealthy Weathered Western Whimsical Whole Wide Wild Wily Windy Wintry Wistful \
    Witty Wondrous Woolly Worthy Wry Yielding Young Youthful Zany Zealous Zesty";

/// The words the second half of a generated name is taken from.
const NOUNS: &str = "Acorn Agate Albatross Alder Almond Aloe Alpaca Amethyst Amulet \
    Anchor Antelope Anvil Apple Apricot Arrow Aspen Aster Atoll Aurora Badger \
    Ballad Banjo Barley Basin Basket Bat Bay Beach Beacon Bear Beech Beetle Bell \
    Bellows Bench Berry Birch Bison Bliss Bluebird Bluff Boar Boat Bounty Bracelet \
    Bramble Breeze Brook Broom Cabin Candle Canyon Caribou Carpet Cascade Castle \
    Cat Cave Cello Chain Channel Charm Cheer Cheetah Chest Chestnut Cider Cinder \
    Citrus Clarinet Cliff Clock Cloud Clover Coast Cobalt Coconut Comet Compass \
    Copper Corn Cottage Cove Cow Coyote Crab Cradle Cranberry Crane Crate Creek \
    Crescent Crocodile Crocus Crown Curlew Cypress Daffodil Daisy Dance Dandelion \
    Dawn Deer Delight Delta Diamond Dingo Dog Dogwood Dolphin Dome Dove Dragonfly \
    Dream Drizzle Drum Duck Dugong Dune Echo Eclipse Eel Egret Elder Elephant Elk \
    Elm Ember Estuary Falcon Farm Feather Fennel Fern Ferret Fiddle Fife Fig Fir \
    Fjord Flute Fog Forge Fortress Fortune Fountain Fox Foxglove Frog Frost Furnace \
    Gala Galaxy Galleon Garnet Gazelle Gem Geyser Ginger Glacier Glade Glee Glow \
    Goat Goblet Gold Gondola Gorge Gourd Grace Grain Granite Grape Grove Hail Hall \
    Hammer Harbor Hare Harmony Harp Harvest Haven Hazel Hearth Heather Helmet Heron \
    Hibiscus Hickory Hill Holly Honey Hope Horizon Horse Hound Humor Hut Ibex Ibis \
    Inlet Inn Iris Iron Island Isle Ivy Jackal Jaguar Jasmine Javelin Jet Jewel \
    Jubilee Juniper Kangaroo Kelp Kestrel Kettle Kite Kitten Koala Ladder Lagoon \
    Lake Lamp Lantern Lapwing Larch Lark Laurel Lavender Lead Lemon Lentil Leopard \
    Lily Linden Lion Llama Lodge Loom Loon Lotus Lullaby Lute Macaw Magnolia Malt \
    Mandarin Maple Marble Marigold Marina Marsh Meadow Melody Mercury Merlin Mesa \
    Meteor Mill Mirror Mirth Mist Mole Moose Mosaic Moss Mountain Mouse Mulberry \
    Muse Mushroom Narwhal Nebula Nectar Nettle Newt Nickel Nightjar Noodle Nova \
    Nuthatch Nutmeg Oar Oasis Oboe Obsidian Octopus Ode Olive Onyx Orbit Orchard \
    Orchid Osprey Otter Owl Ox Paddle Palace Palm Panda Panther Parakeet Parrot \
    Parsley Partridge Pavilion Peach Peacock Peanut Pear Pearl Pebble Pecan Pelican \
    Penguin Peninsula Peony Pepper Petunia Pheasant Piano Pickle Pigeon Pine \
    Pineapple Pinnacle Pipe Planet Platinum Platypus Plover Plum Poem Pontoon Pony \
    Poplar Poppy Porcupine Porpoise Prairie Prelude Primrose Prism Puffin Pumpkin \
    Quail Quartz Quasar Quill Quince Rabbit Raft Rail Rainbow Raisin Ram Rapids \
    Reef Reindeer Rice Ridge River Robin Rock Romance Rook Rosemary Rowan Ruby \
    Rudder Saddle Saffron Saga Sage Salt Sand Sandpiper Sapphire School Sconce \
    Scroll Serenade Shed Sheep Shingle Shore Shrike Sleet Sloth Snake Snipe Snow \
    Sonata Sonnet Spade Sparrow Spider Spinach Spirit Spoon Spoonbill Sprig Spring \
    Spruce Squash Squirrel Staff Stag Starling Steel Stoat Stork Storm Story Stove \
    Sturgeon Summit Sundial Sunflower Swallow Swan Sycamore Tale Tassel Teak Tempo \
    Tern Terrace Thicket Thimble Thistle Thornbill Thrush Thunder Thyme Tide Tiger \
    Timpani Toad Topaz Torch Tortoise Toucan Tower Trestle Trombone Trowel Trumpet \
    Tuba Tuber Tulip Tundra Turkey Turquoise Turret Turtle Twine Umbra Umbrella \
    Valley Vapor Verse Vessel Villa Viola Violet Violin Vireo Voyage Wagon Walnut \
    Walrus Waltz Warbler Waterfall Wheat Wicket Wigeon Willow Wind Windmill Wish \
    Wisteria Wombat Woodcock Wren Yak Yew Yogurt Yoke Zebra Zenith Zephyr Zinnia \
    Zodiac";

/// Every word holds ASCII letters only, so a generated name breaks no
/// character rule, and none is longer than its list's longest
/// ([`MAX_ADJECTIVE_LENGTH`], [`MAX_NOUN_LENGTH`]).
const _: () = assert!(
    words_are_letters(ADJECTIVES, MAX_ADJECTIVE_LENGTH)
        && words_are_letters(NOUNS, MAX_NOUN_LENGTH)
);

/// Each list holds [`WORD_LIST_LENGTH`] words, so the name space a pick
/// draws from is the size the collision odds are counted over.
const _: () =
    assert!(word_count(ADJECTIVES) == WORD_LIST_LENGTH && word_count(NOUNS) == WORD_LIST_LENGTH);

/// Each list is alphabetical, which also means no word appears twice in
/// that list, so each index of a list names a different word.
const _: () = assert!(words_are_alphabetical(ADJECTIVES) && words_are_alphabetical(NOUNS));

/// The two lists hold no word in common, so a generated name never joins
/// a word to itself.
const _: () = assert!(words_are_disjoint(ADJECTIVES, NOUNS));

/// Whether every word of `words` (separated by single spaces) holds ASCII
/// letters only and at most `max_length` of them.
const fn words_are_letters(words: &str, max_length: usize) -> bool {
    let bytes = words.as_bytes();
    let mut word_length = 0;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b' ' {
            if word_length == 0 || word_length > max_length {
                return false;
            }
            word_length = 0;
        } else if !byte.is_ascii_alphabetic() {
            return false;
        } else {
            word_length += 1;
        }
        index += 1;
    }
    word_length > 0 && word_length <= max_length
}

/// The number of words in `words`, separated by single spaces.
const fn word_count(words: &str) -> usize {
    let bytes = words.as_bytes();
    let mut count = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b' ' {
            count += 1;
        }
        index += 1;
    }
    count + 1
}

/// How two byte ranges of words sort: negative when the first is the
/// smaller word, zero when both hold the same letters, positive otherwise.
const fn compare_words(
    first: &[u8],
    first_range: (usize, usize),
    second: &[u8],
    second_range: (usize, usize),
) -> i32 {
    let first_length = first_range.1 - first_range.0;
    let second_length = second_range.1 - second_range.0;
    let mut offset = 0;
    while offset < first_length && offset < second_length {
        let first_byte = first[first_range.0 + offset];
        let second_byte = second[second_range.0 + offset];
        if first_byte != second_byte {
            return first_byte as i32 - second_byte as i32;
        }
        offset += 1;
    }
    first_length as i32 - second_length as i32
}

/// Whether every word of `words` sorts strictly after the one before it,
/// one pass over the list: no word appears twice when it does, which is
/// how a list of this size is kept duplicate-free at compile time.
const fn words_are_alphabetical(words: &str) -> bool {
    let bytes = words.as_bytes();
    let mut previous: Option<(usize, usize)> = None;
    let mut word_start = 0;
    let mut position = 0;
    while position <= bytes.len() {
        if position == bytes.len() || bytes[position] == b' ' {
            let word_range = (word_start, position);
            if let Some(previous_range) = previous
                && compare_words(bytes, previous_range, bytes, word_range) >= 0
            {
                return false;
            }
            previous = Some(word_range);
            word_start = position + 1;
        }
        position += 1;
    }
    true
}

/// Whether two lists, each sorted, hold no word in common: a merge steps
/// through both at once and finds the same word on both sides never.
const fn words_are_disjoint(first: &str, second: &str) -> bool {
    let (first_bytes, second_bytes) = (first.as_bytes(), second.as_bytes());
    let mut first_position = 0;
    let mut second_position = 0;
    while first_position < first_bytes.len() && second_position < second_bytes.len() {
        let mut first_end = first_position;
        while first_end < first_bytes.len() && first_bytes[first_end] != b' ' {
            first_end += 1;
        }
        let mut second_end = second_position;
        while second_end < second_bytes.len() && second_bytes[second_end] != b' ' {
            second_end += 1;
        }
        let order = compare_words(
            first_bytes,
            (first_position, first_end),
            second_bytes,
            (second_position, second_end),
        );
        if order == 0 {
            return false;
        }
        if order < 0 {
            first_position = first_end + 1;
        } else {
            second_position = second_end + 1;
        }
    }
    true
}

/// The `pool_signature` a node on `chain` builds its coinbase tag from.
///
/// On Bitcoin Cash it is [`resolve_operator_name`]: the configured name
/// (`Unknown`, the opt-out, among them) or the name generated and kept in
/// `name_file`. On the Bitcoin chain it is `configured` as it is and
/// `name_file` is never touched.
pub fn operator_signature(
    chain: Chain,
    configured: Option<&str>,
    name_file: &Path,
) -> Option<String> {
    match chain {
        Chain::BitcoinCash => Some(resolve_operator_name(configured, name_file)),
        Chain::Bitcoin => configured.map(str::to_string),
    }
}

/// The operator line this node writes: `configured` when it names an
/// operator, else the name held in `name_file`, made there on the first
/// start that needs one.
///
/// A configured name is passed on as it is, for the coinbase tag rules to
/// fit as they fit every name: this adds no rule of its own. `Unknown` is
/// such a name, and the tag writes it as `Unknown`, the line of a node that
/// names no operator, so it is the opt-out and leaves `name_file` alone.
pub fn resolve_operator_name(configured: Option<&str>, name_file: &Path) -> String {
    if let Some(configured) = configured
        && names_an_operator(configured)
    {
        return configured.to_string();
    }
    load_or_create(name_file)
}

/// What `pool_signature` says counts as an operator, the same reading
/// `operator_line` makes, with the same blanks and slashes dropped at its
/// ends: not unset, not blank and not `P2Poolv2`, the old default, each of
/// which named no operator.
fn names_an_operator(configured: &str) -> bool {
    let trimmed = trim_name(configured);
    !trimmed.is_empty() && trimmed != COINBASE_TAG_MARKER
}

/// The name in `name_file`, or a new one written there: a file that does
/// not exist yet or does not hold a usable name gives a new name picked at
/// random, and a name that cannot be made usable degrades to
/// [`UNKNOWN_OPERATOR`], what this node wrote before it generated names,
/// with the reason logged.
fn load_or_create(name_file: &Path) -> String {
    match fs::read_to_string(name_file) {
        Ok(contents) => {
            let held = contents.trim().to_string();
            match unusable_reason(&held) {
                Some(reason) => warn!(
                    "The operator name in {} is unusable ({reason}); a new one is written there",
                    name_file.display()
                ),
                None => return held,
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            "Cannot read the operator name in {}: {error}; a new one is written there",
            name_file.display()
        ),
    }
    let generated = generate();
    match unusable_reason(&generated) {
        Some(reason) => {
            warn!(
                "The generated operator name {generated:?} is unusable ({reason}); the operator line is {UNKNOWN_OPERATOR}"
            );
            UNKNOWN_OPERATOR.to_string()
        }
        None => {
            write_name(name_file, &generated);
            info!(
                "The operator line of the coinbase tag is {generated:?}, generated on the first start and kept in {}",
                name_file.display()
            );
            generated
        }
    }
}

/// Why `name` cannot go on the operator line, `None` when it can: the
/// coinbase name rules within [`MIN_OPERATOR_ROOM`], and never a name the
/// tag rules read as no operator.
fn unusable_reason(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("it is empty".to_string());
    }
    if name == UNKNOWN_OPERATOR || name == COINBASE_TAG_MARKER {
        return Some("the tag writes it for a pool with no operator".to_string());
    }
    check_coinbase_name(name, MIN_OPERATOR_ROOM).err()
}

/// A new name: one adjective and one noun, each picked uniformly at random.
///
/// The pick is random and draws on nothing this node holds, so the name
/// tells nothing about its keys or its peer identity. It is written down
/// once and read back on every later start.
fn generate() -> String {
    let mut rng = thread_rng();
    name_at(
        rng.gen_range(0..WORD_LIST_LENGTH),
        rng.gen_range(0..WORD_LIST_LENGTH),
    )
}

/// The adjective at `adjective` joined to the noun at `noun`, each index
/// wrapping around the end of its list.
fn name_at(adjective: usize, noun: usize) -> String {
    format!("{}{}", word_at(ADJECTIVES, adjective), word_at(NOUNS, noun))
}

/// The word `index` counts to in `words` (separated by single spaces),
/// wrapping around the end of the list.
fn word_at(words: &str, index: usize) -> &str {
    let count = word_count(words);
    words.split(' ').nth(index % count).unwrap_or_default()
}

/// Keep `name` at `name_file` through a temporary file renamed over it, so
/// a crash mid-write never leaves part of a name that a later start would
/// read as a whole one. The directory beside the store is made when it is
/// missing. A failure here is a warning, never a stop: the name this start
/// uses is in memory either way, and the next start makes one again.
fn write_name(name_file: &Path, name: &str) {
    let temporary = name_file.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        if let Some(parent) = name_file
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&temporary)?;
        file.write_all(name.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, name_file)
    };
    if let Err(error) = write() {
        warn!(
            "Cannot keep the operator name in {}: {error}; a later start makes another one",
            name_file.display()
        );
    }
}

#[cfg(test)]
mod tests;
