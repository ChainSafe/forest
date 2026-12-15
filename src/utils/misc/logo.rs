// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use dialoguer::console::Term;
use tracing::info;

use crate::{networks::NetworkChain, shim::version::NetworkVersion};

/// Displays the network logo/ASCII art if available.
pub fn display_chain_logo(chain: &NetworkChain) {
    // Non-interactive terminal - don't print the logo to avoid polluting prod-like environments.
    if !Term::stderr().is_term() {
        return;
    }
    match chain {
        NetworkChain::Butterflynet => {
            reveal_butterfly_logo();
        }
        NetworkChain::Mainnet | NetworkChain::Calibnet | NetworkChain::Devnet(_) => {
            // no logo for these networks (yet)
        }
    };
}

pub fn reveal_upgrade_logo(network_version: NetworkVersion) {
    // Non-interactive terminal - don't print the logo to avoid polluting prod-like environments.
    if !Term::stderr().is_term() {
        return;
    }
    match network_version {
        NetworkVersion::V23 => reveal_waffle_upgrade(),
        NetworkVersion::V24 => reveal_tuktuk_upgrade(),
        NetworkVersion::V25 => reveal_teep_upgrade(),
        NetworkVersion::V27 => reveal_golden_week_upgrade(),
        NetworkVersion::V28 => reveal_fire_horse_upgrade(),
        NetworkVersion::V29 => reveal_solstice_upgrade(),
        NetworkVersion::V30 => reveal_nv30_upgrade(),
        _ => reveal_three_trees(),
    }
}

/// Reveals three trees arranged in an order that resemble the forest logo.
/// To be used at anyone's convenience.
fn reveal_three_trees() {
    info!(
        r###"
                           ███████
                     ███████████████████
                     ███████████████████
                     ███████████████████
                       ▄█████████████▄
                    ▄███████████████████▄
                 ███████████████████████████
                 ██████ █████████████ ██████
                     ▄▄███████████████▄▄
               ███████████████████████████████
              ████████████ ███████ ████████████
             ██████████▀   ███████   ▀██████████
                           ███████
             ███████       ███████       ███████
       ███████████████████ ███████ ███████████████████
       ███████████████████         ███████████████████
       ███████████████████         ███████████████████
         ▄█████████████▄             ▄█████████████▄
      ▄███████████████████▄       ▄███████████████████▄
   ███████████████████████████ ███████████████████████████
   ██████ █████████████ ██████ ██████ █████████████ ██████
       ▄▄███████████████▄▄         ▄▄███████████████▄▄
  █████████████████████████████████████████████████████████
 ███████████ ███████ ███████████████████ ███████ ███████████
█████████▀   ███████   ▀█████████████▀   ███████   ▀█████████
             ███████                     ███████
             ███████                     ███████
             ███████                     ███████
"###
    );
}

/// Reveals a beautiful Belgian waffle. A keen eye may notice that the waffle is built out of
/// smaller waffles.
fn reveal_waffle_upgrade() {
    info!(
        r###"
                                                                                
                                       ##                                       
                                    #### ###                                    
                                    ##    ##                                    
                      ######        ##    ##        ######                      
                     ##    ##      ###    ###      ##    ##                     
                    ###    ###########    ###########    ###                    
                   ####    ##       ##    ##       ##    ####                   
               ########    ###########    ###########    ########               
             #########      #########      #########      #########             
            ##                                                    ##            
            ###                                                  ###            
              #########    ###########    ###########    #########              
                 ##  ##    ##       ##    ##       ##    ##  ##                 
                 ##  ##    ##       ##    ##       ##    ##  ##                 
                 ##  ##    ##       ##    ##       ##    ##  ###                
              ####   ##    ##       ##    ##       ##    ##   ####              
         ##############    ###########    ###########    ##############         
        ##                                                            ##        
        ###                                                           ##        
         ##############    ###########    ###########    ##############         
               ###   ##    ##       ##    ##       ##    ##   ###               
                 ##  ##    ##       ##    ##       ##    ##  ##                 
                 ##  ##    ##       ##    ##       ##    ##  ##                 
                ###  ##    ##       ##    ##       ##    ##   ##                
             ##########    ###########    ###########    ##########             
            ##                                                    ##            
            ##                                                    ##            
             ##########    ###########    ###########    ##########             
                 ######    ##       ##    ##       ##    ######                 
                    ###    ## ####  ##    ##  #### ##    ###                    
                     ##    ####  #####    #####  ####    ##                     
                     ##    ##       ##    ###      ##    ##                     
                      ######        ##    ##        ######                      
                                    ##    ##                                    
                                     ######                       

        "###
    );
}

/// Reveals a speedy `TukTuk`, the symbol and the codename of the `NV24` upgrade.
fn reveal_tuktuk_upgrade() {
    info!(
        r###"
                                                                                
            ████████████████████████████████████████████████                    
          ████████████████████████████████████████████████                      
         █████████████               ██                ███ ███████              
        ██████████████               ██                 ██                      
        ██████████████               ██                 ███   █                 
        ██████████████               ██                 ███   ██                
        ██████████████               ██                 ███    ██               
        ██████████████               ██                 ███     █               
        ██████████████               ███                ███     ██              
        ██████████████               ████               ███      █              
        ██████████████               ████               ██████████              
                                       ███                                      
        ████████████████            ███ ██              ██████████              
        ████████████████            ███  █              ██████████              
        █████████████████ ████      ████ ██████████     ██████████              
        █████████████████           █████               ██████████              
       ██████████████████ ██        █████ ███████       █████████               
       ██████████████████  █        █████ ███████       ███████                 
       ██████████████████  █        █████ ███████       ███   ████████          
       ███████      ██████          █████ ███████       ██  ███      ███        
       █████  ██████  ██████       ███████            ██  ███  ██████           
       ███  ███    ███  ████████████████████████████████ ██  ███    ███         
           ███ ████ ███                                  ██ ███ ████ ███        
           ██  ████  ██                                     ██  ████  ██        
            ██      ██                                       ██      ██         
             ████████                                         ████████    

        "###
    );
}

/// Reveals a lightning-fast `teep` performed by a world-class fighter; the symbol and the codename
/// of the `NV25` upgrade.
fn reveal_teep_upgrade() {
    info!(
        r###"
                                                                                
               @@@@@@@@                                                         
    @@@@@@@@ @@@@@@@@@@@@                                                       
   @@@       @@@@@@@@@@@@                                                       
             @@@@@@@@@@@     @@@                                                
              @@@@@@@@@@   @@@@@@@                                              
              @@@@@@@@@  @@@@@@@@                                               
             @@@@@@@@@@@@@@@@                                                   
         @@@@@@@@@@@@@@@@@@@                                                    
       @@@@@@@@@@@@@@@@@@@@@                                                    
       @@@@@@@@@@@@@@@@@@@@@@                                                   
        @@@@@@@@@@@@@@@@@@@@@                                                   
         @@@@@@@@@@@@@@@@@@@@@@                                             @@  
           @@@@@@@@@@@@@@@@@@@@@@@                                        @@@   
             @@@@@@@@@@@@@@@@@@@@@@@@@@@   #                      #@@@@@@@@@    
               @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@     
                 @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@       
                   @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@                          
                     @@@@@@@@@@@@@@@@@@@@@@@@@@@@@                              
                      @@@@@@@@@@@@@@@@@@@@@@@                                   
                      @@@@@@@@@@@@@@@@                                          
                      @@@@@@@@@@@@@@                                            
                      @@@@@@@@@@@@@                                             
                       @@@@@@@@@@@@                                             
                       @@@@@@@@@@@@                                             
                       @@@@@@@@@@                                               
                        @@@@@@@@@                                               
                        @@@@@@@@                                                
                        @@@@@@@                                                 
                       #@@@@@@                                                  
                       @@@@@@@                                                  
                       @@@@@@                                                   
                      @@@@@@                                                    
                      @@@@@@                                                    
                      @@@@@                                                     
                      @@@@@                                                     
                      @@@@@                                                     
                      @@@@                                                      
                      @@@                                                       
                      @@@                                                       
                     @@@@                                                       
                     @@@@                                                       
                   @@@@@@                                                       
                 @@@@@@                                                         
                @@@@@@                                                          

                "###
    );
}

/// Reveals a Butterfly logo. A beautiful butterfly that will not enjoy its life for long.
fn reveal_butterfly_logo() {
    info!(
        r###"
               ,,_
           zd$$??=
         z$$P? F:`c,                _
        d$$, `c'cc$$i           ,cd$?R
       $$$$ cud$,?$$$i       ,=P"2?z "
        $" " ?$$$,?$$$.    ,-''`>, bzP
         'cLdb,?$$,?$$$   ,h' "I$'J$P
      ... `?$$$,"$$,`$$h  $$PxrF'd$"
    d$PP""?-,"?$$,?$h`$$,,$$'$F44"
    ?,,_`=4c,?=,"?hu?$`?L4$'? '
       `""?==""=-"" `""-`'_,,,,
               .ccu?m?e?JC,-,"=?
                         """=='?"
    "###
    );
}

/// Reveals the `Golden Week` upgrade logo.
fn reveal_golden_week_upgrade() {
    info!(
        r###"
    黄金周!
        "###
    );
}

fn reveal_fire_horse_upgrade() {
    info!(
        r###"
           ,--,
     _ ___/ /\|
 ,;'( )__, )  ~
//  //   '--; 
'   \     | ^
     ^    ^
        "###
    );
}

/// Reveals the sun standing still on the horizon.
fn reveal_solstice_upgrade() {
    info!(
        r###"
                \   |   /
          `.     \  |  /     .'
            `-.   \ | /   .-'
     - - - - -  .-'''''-.  - - - - -
               (         )
    ~~~~~~~~~~~~`-._____.-'~~~~~~~~~~~~
      ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
        "###
    );
}

// TODO: define upgrade nv30 ascii art
fn reveal_nv30_upgrade() {
    info!("")
}
