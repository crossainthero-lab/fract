// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity 0.8.28;

// One-directional payment channel escrow for ETH (token = address(0)) and
// ERC-20 tokens. The client locks a deposit; the session key signs vouchers;
// the host redeems the highest voucher and the remainder returns to refundTo.
//
// Build (the output is committed as crates/fract-pay-evm/src/FractChannel.bin):
//   solc 0.8.28, optimizer on, 200 runs, creation bytecode only.
//
// Limits by design:
//   * redeem closes the channel. A voucher is only ever spent once.
//   * refund is open to anyone after expiry, but only pays refundTo.
//   * A refundTo that reverts cannot block redeem or refund: its share is
//     credited to claimable[token][refundTo] and withdrawn with withdraw().
//   * The payee push is not wrapped, so a payee that reverts only blocks its own redeem.

interface IERC20Min {
    function transfer(address to, uint256 value) external returns (bool);
    function transferFrom(address from, address to, uint256 value) external returns (bool);
    function balanceOf(address who) external view returns (uint256);
}

contract FractChannel {
    struct Channel {
        address payee;
        address signer;
        address refundTo;
        address token; // address(0) = ETH
        uint256 deposit;
        uint256 paid; // what redeem sent to payee
        uint64 expiry;
        bool used;
        bool closed;
    }

    bytes32 private constant DOMAIN_TYPEHASH =
        keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)");
    bytes32 private constant VOUCHER_TYPEHASH = keccak256("Voucher(bytes32 channelId,uint256 cumulative)");
    bytes32 private constant NAME_HASH = keccak256("FractChannel");
    bytes32 private constant VERSION_HASH = keccak256("1");
    // Refund pushes are capped so a hostile refundTo cannot burn the host's gas.
    uint256 private constant REFUND_PUSH_GAS = 100_000;
    // secp256k1 n / 2: signatures with s above this are malleable and rejected.
    uint256 private constant HALF_N = 0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF5D576E7357A4501DDFE92F46681B20A0;

    mapping(bytes32 => Channel) private channels;
    mapping(address => mapping(address => uint256)) public claimable; // token => account => amount

    uint256 private locked; // reentrancy guard

    event Opened(bytes32 indexed channelId, address indexed opener, address payee, address signer, address token, uint256 deposit, uint64 expiry, address refundTo);
    event Redeemed(bytes32 indexed channelId, uint256 cumulative, uint256 toPayee, uint256 toRefund);
    event Refunded(bytes32 indexed channelId, uint256 amount);
    event Credited(address indexed token, address indexed account, uint256 amount);
    event Withdrawn(address indexed token, address indexed account, address to, uint256 amount);

    modifier nonReentrant() {
        require(locked == 0, "reentrant");
        locked = 1;
        _;
        locked = 0;
    }

    function channelIdFor(address opener, bytes32 salt) public pure returns (bytes32) {
        return keccak256(abi.encode(opener, salt));
    }

    /// EIP-712 digest of a voucher for channelId / cumulative on this chain.
    function voucherDigest(bytes32 channelId, uint256 cumulative) public view returns (bytes32) {
        bytes32 domainSeparator = keccak256(
            abi.encode(DOMAIN_TYPEHASH, NAME_HASH, VERSION_HASH, block.chainid, address(this))
        );
        bytes32 structHash = keccak256(abi.encode(VOUCHER_TYPEHASH, channelId, cumulative));
        return keccak256(abi.encodePacked("\x19\x01", domainSeparator, structHash));
    }

    function getChannel(bytes32 id)
        external
        view
        returns (address payee, address signer, address refundTo, address token, uint256 deposit, uint256 paid, uint64 expiry, bool used, bool closed)
    {
        Channel storage c = channels[id];
        return (c.payee, c.signer, c.refundTo, c.token, c.deposit, c.paid, c.expiry, c.used, c.closed);
    }

    /// Open a channel. For ETH send msg.value == amount. For an ERC-20 the
    /// caller must approve this contract for `amount` first and send no value.
    function open(
        bytes32 salt,
        address payee,
        address signer,
        address token,
        uint256 amount,
        uint64 expiry,
        address refundTo
    ) external payable nonReentrant returns (bytes32 id) {
        require(payee != address(0), "payee is zero");
        require(signer != address(0), "signer is zero");
        require(refundTo != address(0), "refundTo is zero");
        require(amount != 0, "amount is zero");
        require(expiry > block.timestamp, "expiry in the past");

        id = channelIdFor(msg.sender, salt);
        require(!channels[id].used, "channel id already used");

        uint256 received;
        if (token == address(0)) {
            require(msg.value == amount, "value does not match amount");
            received = amount;
        } else {
            require(msg.value == 0, "ETH sent with a token channel");
            received = _pullToken(token, msg.sender, amount);
        }
        require(received != 0, "nothing received");

        // Effects after the pull so the balance difference is known; the
        // reentrancy guard keeps the token from re-entering this contract.
        channels[id] = Channel({
            payee: payee,
            signer: signer,
            refundTo: refundTo,
            token: token,
            deposit: received,
            paid: 0,
            expiry: expiry,
            used: true,
            closed: false
        });
        emit Opened(id, msg.sender, payee, signer, token, received, expiry, refundTo);
    }

    /// Host settles: pays the voucher amount to payee, the rest to refundTo.
    /// Anyone may submit it; the funds only go to the channel's own addresses.
    function redeem(bytes32 id, uint256 cumulative, bytes calldata signature) external nonReentrant {
        Channel storage c = channels[id];
        require(c.used, "no such channel");
        require(!c.closed, "channel closed");
        require(cumulative <= c.deposit, "voucher above deposit");
        address recovered = _recover(voucherDigest(id, cumulative), signature);
        require(recovered != address(0) && recovered == c.signer, "bad voucher signature");

        // Effects first.
        c.closed = true;
        c.paid = cumulative;
        uint256 toRefund = c.deposit - cumulative;
        address token = c.token;
        address payee = c.payee;
        address refundTo = c.refundTo;
        emit Redeemed(id, cumulative, cumulative, toRefund);

        // Interactions.
        if (cumulative != 0) _send(token, payee, cumulative);
        if (toRefund != 0) _payOrCredit(token, refundTo, toRefund);
    }

    /// Client reclaims an unsettled deposit after expiry. Pays only refundTo.
    function refund(bytes32 id) external nonReentrant {
        Channel storage c = channels[id];
        require(c.used, "no such channel");
        require(!c.closed, "channel closed");
        require(block.timestamp >= c.expiry, "not expired");

        c.closed = true;
        uint256 amount = c.deposit;
        address token = c.token;
        address refundTo = c.refundTo;
        emit Refunded(id, amount);
        _payOrCredit(token, refundTo, amount);
    }

    /// Withdraw a balance that could not be pushed to its account.
    function withdraw(address token, address to) external nonReentrant {
        require(to != address(0), "to is zero");
        uint256 amount = claimable[token][msg.sender];
        require(amount != 0, "nothing claimable");
        claimable[token][msg.sender] = 0;
        emit Withdrawn(token, msg.sender, to, amount);
        _send(token, to, amount);
    }

    // ---------------------------------------------------------------- internals

    function _recover(bytes32 digest, bytes calldata sig) private pure returns (address) {
        if (sig.length != 65) return address(0);
        bytes32 r;
        bytes32 s;
        uint8 v;
        assembly {
            r := calldataload(sig.offset)
            s := calldataload(add(sig.offset, 32))
            v := byte(0, calldataload(add(sig.offset, 64)))
        }
        if (v != 27 && v != 28) return address(0);
        if (uint256(s) > HALF_N) return address(0);
        return ecrecover(digest, v, r, s);
    }

    function _pullToken(address token, address from, uint256 amount) private returns (uint256 received) {
        uint256 before = _balanceOf(token, address(this));
        _callToken(token, abi.encodeCall(IERC20Min.transferFrom, (from, address(this), amount)));
        received = _balanceOf(token, address(this)) - before;
    }

    /// Push to refundTo; if the push fails, keep the amount claimable instead of reverting.
    function _payOrCredit(address token, address to, uint256 amount) private {
        if (token == address(0)) {
            (bool ok,) = to.call{value: amount, gas: REFUND_PUSH_GAS}("");
            if (ok) return;
        } else {
            (bool ok, bytes memory data) =
                token.call{gas: REFUND_PUSH_GAS}(abi.encodeCall(IERC20Min.transfer, (to, amount)));
            if (ok && _boolOrEmpty(data)) return;
        }
        claimable[token][to] += amount;
        emit Credited(token, to, amount);
    }

    function _send(address token, address to, uint256 amount) private {
        if (token == address(0)) {
            (bool ok,) = to.call{value: amount}("");
            require(ok, "ETH transfer failed");
        } else {
            _callToken(token, abi.encodeCall(IERC20Min.transfer, (to, amount)));
        }
    }

    function _balanceOf(address token, address who) private view returns (uint256) {
        (bool ok, bytes memory data) = token.staticcall(abi.encodeCall(IERC20Min.balanceOf, (who)));
        require(ok && data.length >= 32, "balanceOf failed");
        return abi.decode(data, (uint256));
    }

    /// Calls a token; accepts tokens that return no bool, rejects false returns.
    function _callToken(address token, bytes memory data) private {
        (bool ok, bytes memory ret) = token.call(data);
        require(ok && _boolOrEmpty(ret), "token call failed");
    }

    function _boolOrEmpty(bytes memory ret) private pure returns (bool) {
        if (ret.length == 0) return true;
        if (ret.length < 32) return false;
        return abi.decode(ret, (bool));
    }
}
